"""The workflows agree with the planner and the gate: every check job reads `selected`, Required
checks needs every upstream job, the Conn workflows are callable with the inputs ci.yml passes, nothing
reads a secret or runs on a self-hosted runner except the reviewed macOS CI/release opt-ins
(ci.yml macos-agent and release-agent-darwin, macos-ipc.yml swift, conn-gpui-checks.yml macos,
conn-ios-checks.yml apple, apple-signing-inputs.yml build-conn-server/build-conn, and
conn-server-release.yml macos/verify-signed on orbit-nick) and the live proofs on orbit-proof, and the moved Conn workflows read
their files from conn/."""

import contextlib
from functools import cache
from graphlib import TopologicalSorter
import gzip
import io
from itertools import product
import json
from pathlib import Path
import math
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest
from unittest import mock

import yaml

# Also when loaded by path from the repository root, which puts only the root on sys.path.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import gate  # noqa: E402
import github  # noqa: E402
import plan as planner  # noqa: E402
import surfaces  # noqa: E402
from test_publishing import load_workflow  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github/workflows"

# GitHub-hosted runner labels; Apple jobs use exactly xcode-27 (the GA macOS 27 arm64 image).
# Custom self-hosted labels such as orbit-mini-vm and orbit-nick are never added here.
HOSTED_RUNNER_RE = re.compile(r"(ubuntu-\d+(\.\d+)?(-arm)?|macos-\d+(\.\d+)?|xcode-27)$")
RUST_HOSTED_RUNS_ON = "${{ github.event.repository.private && 'ubuntu-24.04-8core' || 'ubuntu-24.04' }}"
# Shared reviewed trust predicate for the reviewed self-hosted macOS CI opt-in jobs.
SELF_HOSTED_TRUST_CONDITION = (
    "github.repository == 'hardimpactdev/orbit'"
    " && ((github.actor != ''"
    " && !endsWith(github.actor, '[bot]')"
    " && github.triggering_actor != ''"
    " && !endsWith(github.triggering_actor, '[bot]')"
    " && github.event.sender.type == 'User'"
    " && ((github.event_name == 'push' && github.ref == 'refs/heads/main')"
    " || (github.event_name == 'merge_group'"
    " && startsWith(github.ref, 'refs/heads/gh-readonly-queue/main/pr-')"
    " && github.actor_id == '18613261')"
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
    " && ((github.event.pull_request.user.type == 'Bot'"
    " && github.event.pull_request.user.login == 'orbit-nckrtl[bot]'"
    " && github.event.pull_request.user.id == 331678173)"
    " || (github.event.pull_request.user.type == 'User'"
    " && github.event.pull_request.user.login != ''"
    " && !endsWith(github.event.pull_request.user.login, '[bot]')"
    " && github.event.pull_request.user.id == 18613261))"
    " && ((github.actor == 'orbit-nckrtl[bot]'"
    " && github.actor_id == '331678173'"
    " && (github.triggering_actor == 'orbit-nckrtl[bot]' || github.triggering_actor == 'nckrtl')"
    " && github.event.sender.type == 'Bot'"
    " && github.event.sender.login == 'orbit-nckrtl[bot]'"
    " && github.event.sender.id == 331678173)"
    " || (github.actor != ''"
    " && !endsWith(github.actor, '[bot]')"
    " && github.actor_id == '18613261'"
    " && github.triggering_actor != ''"
    " && !endsWith(github.triggering_actor, '[bot]')"
    " && github.triggering_actor == github.actor"
    " && github.event.sender.type == 'User'"
    " && github.event.sender.id == 18613261)))"
    " || (github.event_name == 'push'"
    " && github.ref == 'refs/heads/main'"
    " && github.actor == 'github-merge-queue[bot]'"
    " && github.actor_id == '118344674'"
    " && (github.triggering_actor == 'github-merge-queue[bot]' || github.triggering_actor == 'nckrtl')"
    " && github.event.sender.type == 'Bot'"
    " && github.event.sender.login == 'github-merge-queue[bot]'"
    " && github.event.sender.id == 118344674)"
    " || (github.event_name == 'merge_group'"
    " && startsWith(github.ref, 'refs/heads/gh-readonly-queue/main/pr-')"
    " && github.actor == 'orbit-nckrtl[bot]'"
    " && github.actor_id == '331678173'"
    " && (github.triggering_actor == 'orbit-nckrtl[bot]' || github.triggering_actor == 'nckrtl')"
    " && github.event.sender.type == 'Bot'"
    " && github.event.sender.login == 'orbit-nckrtl[bot]'"
    " && github.event.sender.id == 331678173))"
)


RELEASE_SELF_HOSTED_TRUST_CONDITION = (
    "github.repository == 'hardimpactdev/orbit'"
    " && (github.event_name == 'workflow_dispatch'"
    " || (github.event_name == 'push'"
    " && github.ref_type == 'tag'"
    " && startsWith(github.ref, 'refs/tags/conn-server-v')))"
    " && ((github.actor != ''"
    " && !endsWith(github.actor, '[bot]')"
    " && github.actor_id == '18613261'"
    " && github.triggering_actor != ''"
    " && !endsWith(github.triggering_actor, '[bot]')"
    " && github.triggering_actor == github.actor"
    " && github.event.sender.type == 'User'"
    " && github.event.sender.id == 18613261)"
    " || (github.actor == 'orbit-nckrtl[bot]'"
    " && github.actor_id == '331678173'"
    " && github.triggering_actor == 'orbit-nckrtl[bot]'"
    " && github.event.sender.type == 'Bot'"
    " && github.event.sender.login == 'orbit-nckrtl[bot]'"
    " && github.event.sender.id == 331678173))"
)


MAIN_LINUX_RELEASE_TRUST_CONDITION = (
    "github.repository == 'hardimpactdev/orbit'"
    " && github.event_name == 'push'"
    " && github.ref == 'refs/heads/main'"
    " && ((github.actor != ''"
    " && !endsWith(github.actor, '[bot]')"
    " && github.triggering_actor != ''"
    " && !endsWith(github.triggering_actor, '[bot]')"
    " && github.event.sender.type == 'User')"
    " || (github.actor == 'github-merge-queue[bot]'"
    " && github.actor_id == '118344674'"
    " && (github.triggering_actor == 'github-merge-queue[bot]' || github.triggering_actor == 'nckrtl')"
    " && github.event.sender.type == 'Bot'"
    " && github.event.sender.login == 'github-merge-queue[bot]'"
    " && github.event.sender.id == 118344674))"
)


def _self_hosted_mac_runs_on(flag_var, runner_label):
    return f"${{{{ vars.{flag_var} == 'true' && {SELF_HOSTED_TRUST_CONDITION} && '{runner_label}' || 'xcode-27' }}}}"


def _self_hosted_main_linux_release_runs_on(flag_var, runner_label):
    return f"${{{{ vars.{flag_var} == 'true' && {MAIN_LINUX_RELEASE_TRUST_CONDITION} && '{runner_label}' || 'ubuntu-24.04' }}}}"


def _self_hosted_release_mac_runs_on(flag_var, runner_label):
    return f"${{{{ vars.{flag_var} == 'true' && {RELEASE_SELF_HOSTED_TRUST_CONDITION} && '{runner_label}' || 'xcode-27' }}}}"


ORBIT_NICK_RUNS_ON = _self_hosted_mac_runs_on("ORBIT_NICK_CI_ENABLED", "orbit-nick")
ORBIT_STUDIO_RUNS_ON = _self_hosted_mac_runs_on("ORBIT_NICK_CI_ENABLED", "orbit-studio")
# Retired route, kept only to prove the policy refuses it.
RETIRED_MINI_VM_RUNS_ON = _self_hosted_mac_runs_on("ORBIT_MINI_VM_ENABLED", "orbit-mini-vm")
ORBIT_NICK_RELEASE_RUNS_ON = _self_hosted_release_mac_runs_on("ORBIT_NICK_CI_ENABLED", "orbit-nick")
ORBIT_LINUX_RELEASE_RUNS_ON = _self_hosted_main_linux_release_runs_on("ORBIT_LINUX_RELEASE_CI_ENABLED", "orbit-linux-release")
REVIEWED_PR_SELF_HOSTED_RUNS_ON = {
    ("ci.yml", "macos-agent"): ORBIT_STUDIO_RUNS_ON,
    ("ci.yml", "release-agent-darwin"): ORBIT_STUDIO_RUNS_ON,
    ("macos-ipc.yml", "swift"): ORBIT_STUDIO_RUNS_ON,
    ("conn-gpui-checks.yml", "macos"): ORBIT_STUDIO_RUNS_ON,
    ("conn-ios-checks.yml", "apple"): ORBIT_STUDIO_RUNS_ON,
    ("apple-signing-inputs.yml", "build-conn-server"): ORBIT_STUDIO_RUNS_ON,
    ("apple-signing-inputs.yml", "build-conn"): ORBIT_STUDIO_RUNS_ON,
    ("apple-signing-inputs.yml", "build-orbit"): ORBIT_STUDIO_RUNS_ON,
    ("apple-signing-inputs.yml", "build-ios"): ORBIT_STUDIO_RUNS_ON,
}
REVIEWED_MAIN_LINUX_RELEASE_RUNS_ON = {
    ("ci.yml", "release-binaries"): ORBIT_LINUX_RELEASE_RUNS_ON,
}
REVIEWED_RELEASE_SELF_HOSTED_RUNS_ON = {
    ("conn-server-release.yml", "macos"): ORBIT_NICK_RELEASE_RUNS_ON,
    ("conn-server-release.yml", "verify-signed"): ORBIT_NICK_RELEASE_RUNS_ON,
}
REVIEWED_SELF_HOSTED_RUNS_ON = (
    REVIEWED_PR_SELF_HOSTED_RUNS_ON
    | REVIEWED_MAIN_LINUX_RELEASE_RUNS_ON
    | REVIEWED_RELEASE_SELF_HOSTED_RUNS_ON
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
    r"|\b(?:needs\.[\w-]+\.(?:outputs\.[\w-]+|result)|steps\.[\w-]+\.outputs\.[\w-]+|github\.[\w.]+|vars\.\w+|runner\.\w+|env\.\w+|inputs\.\w+|matrix\.[\w.]+)\b"
    r"|&&|\|\||!(?!=)"
)


@cache
def _compile_github_expression(expression):
    """Compile each routing expression once, keeping the event context out of the cache."""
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
        return f"_GHValue(context.get({token!r}))"

    return compile(_GH_EXPR_PART.sub(replace, text).strip(), "<workflow expression>", "eval")


def eval_github_expression(expression, context):
    """Evaluate a GitHub Actions expression with case-insensitive/numeric equality and endsWith."""
    return eval(
        _compile_github_expression(expression),
        {"__builtins__": {}},
        {
            "context": context,
            "_GHValue": _GHValue,
            "true": True,
            "false": False,
            "always": lambda: True,
            "endsWith": lambda value, suffix: str(value).lower().endswith(str(suffix).lower()),
            "startsWith": lambda value, prefix: str(value).lower().startswith(str(prefix).lower()),
            "format": lambda fmt, *args: _GHValue(str(fmt).format(*[str(a) for a in args])),
        },
    )  # noqa: S307 - evaluates the repo's own workflow expressions


def runner_policy_problem(workflow_name, job_name, runner):
    """Return None when `runner` satisfies the workflow runner policy, else an error message."""
    if "self-hosted" in str(runner):
        return f"{workflow_name} {job_name}: uses self-hosted label ({runner!r})"
    if (workflow_name, job_name) in REVIEWED_SELF_HOSTED_RUNS_ON:
        expected = REVIEWED_SELF_HOSTED_RUNS_ON[(workflow_name, job_name)]
        if runner != expected:
            return f"{workflow_name} {job_name}: expected exact reviewed self-hosted routing expression, got {runner!r}"
        return None
    if "vars." in str(runner):
        return f"{workflow_name} {job_name}: vars.* is forbidden in runs-on ({runner!r})"
    if not isinstance(runner, str) or HOSTED_RUNNER_RE.fullmatch(runner) is None:
        return f"{workflow_name} {job_name}: {runner!r} is not an allowed GitHub-hosted runner"
    return None


# The runner labels the Hub accepts for macOS builds it signs: hosted `xcode-27`, plus the operator
# setting ORBIT_MACOS_BUILD_RUNNER_LABELS (`is_trusted_runner` in
# crates/hub-projects/src/github/release/signing.rs). Add a label here only after the Hub's
# setting has it: the Hub refuses other builds with `macos_signing.ci_runner_untrusted`.
HUB_SIGNING_RUNNER_LABELS = {"xcode-27", "orbit-studio"}


def signing_runner_problem(runner):
    """Return None when every label `runner` can resolve to is one the Hub signs, else an error."""
    routed = re.fullmatch(r"\$\{\{ .+ && '([^']+)' \|\| '([^']+)' \}\}", str(runner))
    labels = set(routed.groups()) if routed else {str(runner)}
    if refused := sorted(labels - HUB_SIGNING_RUNNER_LABELS):
        return f"the Hub does not sign builds from {refused}; add the label to ORBIT_MACOS_BUILD_RUNNER_LABELS first"
    return None


@cache
def linux_bash():
    """The first Bash 4 or newer on PATH, as on the Linux runners: macOS's own 3.2 has no `mapfile`
    and goes on after a failed `[[ ]]` under `set -e`."""
    for folder in os.get_exec_path():
        bash = Path(folder) / "bash"
        if os.access(bash, os.X_OK) and subprocess.run(
                [bash, "-c", "(( BASH_VERSINFO[0] >= 4 ))"], capture_output=True).returncode == 0:
            return str(bash)
    raise unittest.SkipTest("needs Bash 4 or newer, as on the Linux runners")


def load(name):
    document = load_workflow(name)
    # YAML 1.1 reads the `on:` key as True.
    document["on"] = document.pop(True, document.get("on"))
    return document


class WorkflowTests(unittest.TestCase):
    def setUp(self):
        self.ci = load("ci.yml")
        self.jobs = self.ci["jobs"]

    def run_linux_release_build(self, releases, *, embed=True):
        """The real `release-binaries` build step, with a `cargo` stub that writes each requested binary as a script
        answering `--version` with the commit CI embedded (ORBIT_*_BUILD_COMMIT) or else the package version."""
        step = next(s for s in self.jobs["release-binaries"]["steps"] if s.get("id") == "build")
        self.assertEqual(step["env"]["RELEASES"], "${{ needs.admission.outputs.releases }}")
        self.assertEqual(step["env"]["RELEASE_PACKAGES"], "${{ needs.admission.outputs.release_packages }}")
        sha = "c" * 40
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        bin_dir, target = tmp / "bin", tmp / "target"
        bin_dir.mkdir()
        (bin_dir / "cargo").write_text(
            "#!/usr/bin/env bash\nset -euo pipefail\necho \"$*\" >> \"$CARGO_LOG\"\nmkdir -p \"$CARGO_TARGET_DIR/release\"\n"
            "while (( $# )); do\n  if [[ $1 == --bin ]]; then\n    shift\n"
            "    var=ORBIT_${1#orbit-}_BUILD_COMMIT; var=${var^^}; commit=${!var:-0.1.0}\n"
            "    printf '#!/bin/bash\\necho \"%s %s\"\\n' \"$1\" \"$commit\" > \"$CARGO_TARGET_DIR/release/$1\"\n"
            "    chmod +x \"$CARGO_TARGET_DIR/release/$1\"\n  fi\n  shift\ndone\n")
        (bin_dir / "jq").write_text(
            "#!/usr/bin/env python3\nimport json, sys\ndata = json.load(sys.stdin)\n"
            "if sys.argv[1:] == ['-r', '.[]']:\n"
            "    for binary in data: print(binary)\n"
            "else:\n"
            "    assert sys.argv[1:4] == ['-er', '--arg', 'binary']\n"
            "    print(data[sys.argv[4]])\n")
        for tool in ("cargo", "jq"):
            (bin_dir / tool).chmod(0o755)
        (bin_dir / "bash").symlink_to(linux_bash())
        # /sbin holds macOS's sha256sum.
        env = {"PATH": f"{bin_dir}:/usr/bin:/bin:/sbin", "RELEASES": json.dumps(releases), "GITHUB_SHA": sha,
               "RELEASE_PACKAGES": json.dumps(planner.RELEASE_PACKAGES),
               "GITHUB_RUN_ATTEMPT": "1", "GITHUB_OUTPUT": str(tmp / "output"), "CARGO_TARGET_DIR": str(target),
               "CARGO_LOG": str(tmp / "cargo.log")}
        if embed:
            env |= {name: sha for name in step["env"] if name.endswith("_BUILD_COMMIT")}
        run = subprocess.run([linux_bash(), "-c", step["run"]], cwd=tmp, env=env, capture_output=True, text=True)
        return run, tmp, sha

    def test_release_binaries_builds_and_smoke_checks_orbit_dns(self):
        job = self.jobs["release-binaries"]
        step = next(s for s in job["steps"] if s.get("id") == "build")
        self.assertEqual(step["env"]["ORBIT_DNS_BUILD_COMMIT"], "${{ github.sha }}")
        self.assertEqual(step["env"]["ORBIT_BUS_BUILD_COMMIT"], "${{ github.sha }}")
        self.assertEqual(step["env"]["ORBIT_HUB_BUILD_COMMIT"], "${{ github.sha }}")
        self.assertIn('"./assets/$binary" --version | grep -Fx "$binary $GITHUB_SHA"', step["run"])
        self.assertEqual(self.jobs["admission"]["outputs"]["dns_changed"], "${{ steps.release_plan.outputs.dns_changed }}")
        for name in ("release-binaries", "publish"):
            self.assertIn("needs.admission.outputs.dns_changed == 'true'", self.jobs[name]["if"], name)
        # The macOS agent build follows the agent alone: orbit-dns has no Darwin build.
        self.assertNotIn("dns_changed", self.jobs["release-agent-darwin"]["if"])
        verify = next(s for s in self.jobs["required"]["steps"] if s.get("name") == "Verify every stage")
        self.assertEqual(verify["env"]["DNS_CHANGED"], "${{ needs.admission.outputs.dns_changed }}")

        run, tmp, sha = self.run_linux_release_build(["orbit-dns"])
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertEqual((tmp / "cargo.log").read_text(), "build --locked --release -p orbit-dns --bin orbit-dns\n")
        asset = f"orbit-dns-{sha}-linux-x86_64"
        self.assertEqual(sorted(p.name for p in (tmp / "assets").iterdir()), [asset, f"{asset}.sha256"])
        self.assertEqual(subprocess.run(["sha256sum", "--check", "--strict", f"{asset}.sha256"],
                                        cwd=tmp / "assets", capture_output=True).returncode, 0)
        # The Hub and orbit-dns in one build: each binary once, with its checksum.
        run, tmp, sha = self.run_linux_release_build(["orbit-hub", "orbit-dns"])
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertEqual((tmp / "cargo.log").read_text(),
                         "build --locked --release -p orbit-hub --bin orbit-hub -p orbit-dns --bin orbit-dns\n")
        # The Hub is an archive of the one binary, as the Hub and the nested-fleet agent unpack it: a regular file
        # `orbit-hub` and nothing else, with no extended header before it. orbit-dns stays bare: nothing unpacks it.
        hub = f"orbit-hub-{sha}-linux-x86_64.tar.gz"
        self.assertEqual({p.name for p in (tmp / "assets").iterdir()},
                         {name + ext for name in (hub, asset) for ext in ("", ".sha256")})
        self.assertEqual(subprocess.run(["sha256sum", "--check", "--strict", f"{hub}.sha256"],
                                        cwd=tmp / "assets", capture_output=True).returncode, 0)
        with tarfile.open(tmp / "assets" / hub, "r:gz") as archive:
            [member] = archive.getmembers()
            self.assertEqual((member.name, member.isreg()), ("orbit-hub", True))
            self.assertEqual(archive.extractfile(member).read(), (tmp / "target/release/orbit-hub").read_bytes())
        with gzip.open(tmp / "assets" / hub) as packed:
            self.assertEqual(packed.read(512)[156:157], b"0", "the first header is the file's own")
        run, _, _ = self.run_linux_release_build(["orbit-hub"], embed=False)
        self.assertNotEqual(run.returncode, 0)
        # A binary without the commit embedded fails the smoke check.
        run, _, _ = self.run_linux_release_build(["orbit-dns"], embed=False)
        self.assertNotEqual(run.returncode, 0)

    def test_release_binaries_builds_and_smoke_checks_orbit_bus(self):
        self.assertEqual(self.jobs["admission"]["outputs"]["bus_changed"], "${{ steps.release_plan.outputs.bus_changed }}")
        for name in ("release-binaries", "publish"):
            self.assertIn("needs.admission.outputs.bus_changed == 'true'", self.jobs[name]["if"], name)
        self.assertNotIn("bus_changed", self.jobs["release-agent-darwin"]["if"])
        verify = next(s for s in self.jobs["required"]["steps"] if s.get("name") == "Verify every stage")
        self.assertEqual(verify["env"]["BUS_CHANGED"], "${{ needs.admission.outputs.bus_changed }}")
        ready = next(s for s in self.jobs["linux-deploy-ready"]["steps"] if "PUBLISH_WANTED" in s.get("env", {}))
        self.assertIn("needs.admission.outputs.bus_changed == 'true'", ready["env"]["PUBLISH_WANTED"])
        run, tmp, sha = self.run_linux_release_build(["orbit-bus"])
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertEqual((tmp / "cargo.log").read_text(), "build --locked --release -p orbit-bus --bin orbit-bus\n")
        asset = f"orbit-bus-{sha}-linux-x86_64"
        self.assertEqual(sorted(p.name for p in (tmp / "assets").iterdir()), [asset, f"{asset}.sha256"])
        # A binary without the commit embedded fails the smoke check.
        run, _, _ = self.run_linux_release_build(["orbit-bus"], embed=False)
        self.assertNotEqual(run.returncode, 0)

    def test_the_nats_jobs_stay_beside_the_bus(self):
        self.assertIn("nats", self.jobs)
        for job in ("verdict", "required"):
            self.assertIn("nats", self.jobs[job]["needs"], job)
        self.assertTrue((ROOT / ".github/workflows/warm-rust-cache.yml").is_file())

    @staticmethod
    def release_dependencies(manifest):
        """The packages a manifest's own build compiles, on any target and under any alias: all but its
        dev-dependencies."""
        found = set()
        for table in (manifest, *manifest.get("target", {}).values()):
            for kind in ("dependencies", "build-dependencies", "build_dependencies"):
                for alias, declared in table.get(kind, {}).items():
                    found.add(declared.get("package", alias) if isinstance(declared, dict) else alias)
        return found

    def test_only_a_dev_dependency_is_no_release_dependency(self):
        for manifest in ('[dependencies]\norbit-bus.workspace = true\n', '[build-dependencies]\norbit-bus = "1"\n',
                         '[dependencies]\nserver = { package = "orbit-bus", path = "../orbit-bus" }\n',
                         "[target.'cfg(unix)'.dependencies]\norbit-bus = { path = \"../orbit-bus\" }\n",
                         '[dependencies.orbit-bus]\npath = "../orbit-bus"\n'):
            with self.subTest(manifest):
                self.assertIn("orbit-bus", self.release_dependencies(tomllib.loads(manifest)))
        self.assertEqual(self.release_dependencies(tomllib.loads('[dev-dependencies]\norbit-bus = "1"\n')), set())

    def test_a_build_commit_is_read_only_by_the_crate_of_the_binary_it_stamps(self):
        """Cargo rebuilds a crate when a variable it reads at compile time changes, and every crate that depends on
        it. The release build stamps another commit each time, so a read below the binary's own crate would rebuild
        everything above it for every release, whatever the warm target holds."""
        step = next(s for s in self.jobs["release-binaries"]["steps"] if s.get("id") == "build")
        stamped = {"ORBIT_HUB_BUILD_COMMIT": "crates/hub", "ORBIT_DNS_BUILD_COMMIT": "crates/dns",
                   "ORBIT_BUS_BUILD_COMMIT": "crates/orbit-bus"}
        self.assertEqual({name for name in step["env"] if name.endswith("_BUILD_COMMIT")}, set(stamped))
        sources = {path: path.read_text() for path in (ROOT / "crates").rglob("*.rs")}
        manifests = {path: path.read_text() for path in ROOT.glob("**/Cargo.toml")
                     if "target" not in path.parts and "node_modules" not in path.parts}
        for variable, folder in stamped.items():
            readers = {path.relative_to(ROOT).as_posix() for path, text in sources.items() if variable in text}
            self.assertTrue(readers, variable)
            self.assertEqual({path for path in readers if not path.startswith(f"{folder}/")}, set(), variable)
            # Nothing a release builds depends on that crate, so nothing else is rebuilt with it. A crate's tests may run
            # the server (`contracts/check_boundaries.py`): a release build compiles no dev-dependency.
            package = re.search(r'^name = "([^"]+)"', (ROOT / folder / "Cargo.toml").read_text(), re.M)[1]
            dependents = {path.relative_to(ROOT).as_posix() for path, text in manifests.items()
                          if package in self.release_dependencies(tomllib.loads(text))}
            self.assertEqual(dependents, set(), variable)

    def test_the_warm_linux_release_build_restores_and_seals_its_source_times(self):
        """On the self-hosted release runner the build stands between `source-mtimes.sh restore` and `seal`
        (test_source_mtimes.py): the restore right before it, on the cache the warm-target step chose, so a step that
        fails earlier leaves the record; the seal right after it, so only a build that succeeded is a base for the next
        and nothing is uploaded from a build that changed its sources."""
        steps = self.jobs["release-binaries"]["steps"]
        build = next(i for i, step in enumerate(steps) if step.get("id") == "build")
        restore, seal = steps[build - 1], steps[build + 1]
        for step, command in ((restore, "restore"), (seal, "seal")):
            self.assertEqual(step["run"], f'bash tools/ci-plan/source-mtimes.sh {command} "$CARGO_TARGET_DIR"')
            # Not on the hosted fallback, whose target comes from rust-cache; and only while every step before passed.
            self.assertEqual(step["if"], "runner.environment != 'github-hosted'")
            self.assertEqual(set(step), {"name", "if", "run"})
        names = [step.get("name") for step in steps]
        warm = names.index("Reuse warm self-hosted release target")
        self.assertIn('echo "CARGO_TARGET_DIR=$target_dir" >> "$GITHUB_ENV"', steps[warm]["run"])
        self.assertLess(warm, build - 1)
        self.assertTrue(steps[build + 2]["uses"].startswith("actions/upload-artifact@"))
        self.assertTrue((ROOT / "tools/ci-plan/source-mtimes.sh").is_file())
        # The macOS release job has no such steps: its record would need this script on macOS.
        self.assertNotIn("source-mtimes", json.dumps(self.jobs["release-agent-darwin"]))

    def test_publish_hands_github_py_the_built_assets_alone(self):
        step = next(s for s in self.jobs["publish"]["steps"]
                    if s.get("name") == "Upload the commit assets to builds-main")
        sha = "a" * 40
        for binary in ("orbit-hub", "orbit-dns", "orbit-bus"):
            with self.subTest(binary=binary), tempfile.TemporaryDirectory() as folder:
                tmp = Path(folder)
                built = tmp / "assets" / "release-linux-attempt-1"
                built.mkdir(parents=True)
                (built / f"{binary}-{sha}-linux-x86_64").write_bytes(b"binary")
                (tmp / "bin").mkdir()
                fake = tmp / "bin" / "python3"
                fake.write_text('#!/bin/sh\necho "$@" > "$PUBLISHED"\n')
                fake.chmod(0o755)
                env = {"PATH": f"{tmp / 'bin'}:{os.environ['PATH']}", "GITHUB_SHA": sha,
                       "BINARIES": json.dumps([binary]), "PUBLISHED": str(tmp / "published")}
                run = subprocess.run([linux_bash(), "-c", step["run"]], cwd=tmp, env=env, capture_output=True, text=True)
                self.assertEqual(run.returncode, 0, run.stderr)
                self.assertEqual((tmp / "published").read_text(),
                                 f'tools/ci-plan/github.py publish assets {sha} ["{binary}"]\n')
                self.assertEqual([p.name for p in built.iterdir()], [f"{binary}-{sha}-linux-x86_64"])

    def test_a_dns_only_main_push_builds_and_publishes_linux_only(self):
        from test_publishing import required, simulate_ci
        out = {"selected": json.dumps(["lint", "rust", "rust-clippy"]), "releases": '["orbit-dns"]',
               "hub_changed": False, "agent_changed": False, "dns_changed": True, "publish": True,
               "apple_sign_agent": True}
        needs = simulate_ci(out)
        self.assertEqual({job: needs[job]["result"] for job in (*gate.RELEASE_JOBS, *gate.APPLE_SIGNING_JOBS)},
                         {"release-binaries": "success", "release-agent-linux-aarch64": "skipped",
                          "release-agent-darwin": "skipped", "publish": "success",
                          "apple-signing-inputs": "skipped"})
        self.assertEqual(required(needs, out), [])
        # orbit-bus alone goes the same way.
        self.assertEqual(simulate_ci(out | {"releases": '["orbit-bus"]', "dns_changed": False, "bus_changed": True}), needs)
        # Without dns_changed nothing builds; a pull request never builds.
        quiet = simulate_ci(out | {"dns_changed": False})
        self.assertTrue(all(quiet[job]["result"] == "skipped" for job in gate.RELEASE_JOBS))
        pr = simulate_ci(out, event="pull_request", ref="refs/pull/1/merge")
        self.assertTrue(all(pr[job]["result"] == "skipped" for job in gate.RELEASE_JOBS))

    def test_triggers(self):
        self.assertEqual(set(self.ci["on"]), {"pull_request", "merge_group", "push", "workflow_dispatch"})
        self.assertEqual(self.ci["on"]["push"], {"branches": ["main"]})
        self.assertNotIn("paths", str(self.ci["on"]))

    def test_deploy_ready_names_and_conditions(self):
        for key, ready, inactive in [
            ("main-deploy-ready", "Main deploy ready", "Deployment gate inactive"),
            ("linux-deploy-ready", "Linux deploy ready", "Linux deployment gate inactive"),
        ]:
            job = self.jobs[key]
            self.assertIn("always()", job["if"])
            for event, ref in product(("push", "pull_request", "merge_group", "workflow_dispatch"),
                                      ("refs/heads/main", "refs/heads/topic")):
                with self.subTest(job=key, event=event, ref=ref):
                    context = {"github.event_name": event, "github.ref": ref}
                    active = event == "push" and ref == "refs/heads/main"
                    self.assertEqual(eval_github_expression(job["if"], context), active)
                    self.assertEqual(str(eval_github_expression(job["name"], context)),
                                     ready if active else inactive)

    def test_the_release_plan_is_recorded_as_one_annotation(self):
        record = self.jobs["linux-deploy-ready"]["steps"][0]
        base, first, head = "b" * 40, "1" * 40, "2" * 40

        def run(base, commits):
            env = {"BASE": base, "COMMITS": commits, "GITHUB_SHA": head, "PATH": os.environ["PATH"]}
            return subprocess.run([linux_bash(), "-c", record["run"]], env=env, capture_output=True, text=True)

        def commit(sha, releases=(), other=()):
            return {"sha": sha, "releases": list(releases), "other_runtimes": list(other)}

        for commits in ([commit(head)],
                        [commit(first), commit(head, ["orbit-hub", "orbit-agent"], ["conn-server-linux-x86_64"])]):
            done = run(base, json.dumps(commits))
            self.assertEqual(done.returncode, 0, done.stderr)
            title, message = "::notice title=Linux release plan::", done.stdout.strip()
            self.assertTrue(message.startswith(title), message)
            self.assertEqual(json.loads(message.removeprefix(title)), {"base": base, "commits": commits})
        # Nothing that could pass for a plan without a base, this commit or a whole entry.
        whole = json.dumps([commit(head)])
        for base, commits, code in [
                ("0" * 40, whole, True), ("", whole, True), (base, "", False), (base, "[]", False),
                (base, json.dumps([commit(first)]), False),
                (base, json.dumps([commit(head), commit(first)]), False),
                (base, json.dumps([{"sha": head, "releases": []}]), False),
                (base, json.dumps([commit(head) | {"releases": "orbit-hub"}]), False),
                (base, json.dumps([commit(head) | {"other_runtimes": [1]}]), False)]:
            with self.subTest(base=base, commits=commits):
                done = run(base, commits)
                self.assertEqual(done.returncode == 0, code, done.stderr)
                self.assertNotIn("::notice", done.stdout)

    def test_linux_deploy_ready_waits_for_checks_and_publication_but_never_for_apple_signing(self):
        job = self.jobs["linux-deploy-ready"]
        self.assertEqual(set(job["needs"]), {"plan", "verdict", "admission", "publish"})
        upstream, queue = set(), list(job["needs"])
        while queue:
            name = queue.pop()
            if name not in upstream:
                upstream.add(name)
                needs = self.jobs[name].get("needs", [])
                queue += [needs] if isinstance(needs, str) else needs
        self.assertNotIn("apple-signing-inputs", upstream)
        self.assertNotIn("required", upstream)
        # The Hub waits for exactly this name.
        source = (ROOT / "crates/hub-projects/src/github/release.rs").read_text()
        self.assertIn('pub const LINUX_CHECK: &str = "Linux deploy ready";', source)
        record, step, covered, checkout, assets = job["steps"]
        # A superseded push still records its plan and answers for its checks. Only the wait for a pair falls away.
        for superseded_by in ("", "b" * 40):
            context = {"needs.admission.outputs.superseded_by": superseded_by}
            self.assertEqual([bool(eval_github_expression(s["if"], context)) for s in (covered, checkout, assets)],
                             [bool(superseded_by), not superseded_by, not superseded_by])
        self.assertNotIn("if", step)
        status, _, summary, log = run_step(covered["run"], {"SUPERSEDED_BY": "b" * 40, "GITHUB_SHA": "a" * 40})
        self.assertEqual(status, 0, log)
        self.assertIn("b" * 40, summary)
        # Nothing before it can fail, so a red push records its plan as well.
        self.assertEqual(record["if"], "needs.plan.result == 'success'")
        self.assertEqual(record["env"], {"BASE": "${{ github.event.before }}",
                                         "COMMITS": "${{ needs.plan.outputs.push_commits }}"})
        self.assertEqual(self.jobs["plan"]["outputs"]["push_commits"], "${{ steps.push_commits.outputs.push_commits }}")
        other = next(s for s in self.jobs["plan"]["steps"] if s.get("id") == "push_commits")
        # From the commit main was at before, never from an older base that an unpublished build is supplemented from,
        # and with what the push changed, not what the release plan adds for earlier pushes.
        self.assertEqual(other["env"]["PUSH_BEFORE"], "${{ github.event.before }}")
        self.assertEqual(other["env"]["CHANGED_RELEASES"], "${{ steps.plan.outputs.releases }}")
        self.assertIn('other_runtimes.py "$PUSH_BEFORE"', other["run"])
        for event, ref in product(("push", "pull_request", "merge_group"), ("refs/heads/main", "refs/heads/topic")):
            self.assertEqual(eval_github_expression(other["if"], {"github.event_name": event, "github.ref": ref}),
                             (event, ref) == ("push", "refs/heads/main"))
        self.assertEqual(checkout["with"], {"fetch-depth": 200, "persist-credentials": False})
        # What covers older pushes answers for every binary. A deployment (below) needs only the fleet's own.
        self.assertEqual(assets["run"], "python3 tools/main_deploy_ready.py --covered")
        for published, expected in (("success", '["orbit-hub"]'), ("skipped", "[]"), ("failure", "[]")):
            context = {"needs.publish.result": published, "needs.admission.outputs.releases": '["orbit-hub"]'}
            self.assertEqual(str(eval_github_expression(assets["env"]["PUBLISHED"], context)), expected)
        # What it published counts there only as the bytes its own publish job built.
        self.assertEqual(self.jobs["publish"]["outputs"], {"built": "${{ steps.upload.outputs.built }}"})
        self.assertIn("github.py publish assets", next(s for s in self.jobs["publish"]["steps"] if s.get("id") == "upload")["run"])
        for built, expected in (('{"a":"b"}', '{"a":"b"}'), ("", "{}")):
            self.assertEqual(str(eval_github_expression(assets["env"]["BUILT"], {"needs.publish.outputs.built": built})), expected)
        results = ("success", "failure", "cancelled", "skipped")
        cases = [(*case, "success", "true") for case in product(results, results, results, ("true", "false"))]
        cases += [("success", "success", "skipped", "false", admission, switch)
                  for admission, switch in product(results, ("true", "false"))]
        for plan, verdict, publish, wanted, admission, switch in cases:
            with self.subTest(plan=plan, verdict=verdict, publish=publish, wanted=wanted, admission=admission, switch=switch):
                env = {"PLAN_RESULT": plan, "VERDICT_RESULT": verdict, "PUBLISH_RESULT": publish,
                       "ADMISSION_RESULT": admission, "ADMISSION_WANTED": switch,
                       "PUBLISH_WANTED": wanted, "PATH": os.environ["PATH"]}
                run = subprocess.run([linux_bash(), "-c", step["run"]], env=env, capture_output=True, text=True)
                ready = (plan == verdict == "success" and publish == ("success" if wanted == "true" else "skipped")
                         and admission == ("success" if switch == "true" else "skipped"))
                self.assertEqual(run.returncode == 0, ready, run.stderr)
        for changed, switch in product((True, False), (True, False)):
            context = {"needs.plan.outputs.publish": str(switch).lower(),
                       "needs.admission.outputs.hub_changed": str(changed).lower(),
                       "needs.admission.outputs.agent_changed": "false", "needs.admission.outputs.dns_changed": "false",
                       "needs.admission.outputs.bus_changed": "false"}
            self.assertEqual(bool(eval_github_expression(step["env"]["PUBLISH_WANTED"], context)), changed and switch)
            self.assertEqual(bool(eval_github_expression(step["env"]["ADMISSION_WANTED"], context)), switch)

    def test_main_deploy_ready_results(self):
        job = self.jobs["main-deploy-ready"]
        self.assertEqual(set(job["needs"]), {"required", "verdict", "admission", "publish"})
        # A superseded commit has no pair a deployment of it could use: it takes the name no deployment waits for.
        context = {"github.event_name": "push", "github.ref": "refs/heads/main",
                   "needs.admission.outputs.superseded_by": "b" * 40}
        self.assertFalse(eval_github_expression(job["if"], context))
        self.assertEqual(str(eval_github_expression(job["name"], context)), "Deployment gate inactive")
        # The Linux check keeps its name, because the Hub reads the push's release plan from it.
        linux = self.jobs["linux-deploy-ready"]
        self.assertTrue(eval_github_expression(linux["if"], context))
        self.assertEqual(str(eval_github_expression(linux["name"], context)), "Linux deploy ready")
        step, checkout, assets = job["steps"]
        self.assertTrue(checkout["uses"].startswith("actions/checkout@"))
        self.assertEqual(checkout["with"], {"fetch-depth": 200, "persist-credentials": False})
        self.assertEqual(assets["run"], "python3 tools/main_deploy_ready.py")
        for published, expected in (("success", '["orbit-hub"]'), ("skipped", "[]"), ("failure", "[]")):
            context = {"needs.publish.result": published, "needs.admission.outputs.releases": '["orbit-hub"]'}
            self.assertEqual(str(eval_github_expression(assets["env"]["PUBLISHED"], context)), expected)
        # What it published counts there only as the bytes its own publish job built.
        self.assertEqual(self.jobs["publish"]["outputs"], {"built": "${{ steps.upload.outputs.built }}"})
        self.assertIn("github.py publish assets", next(s for s in self.jobs["publish"]["steps"] if s.get("id") == "upload")["run"])
        for built, expected in (('{"a":"b"}', '{"a":"b"}'), ("", "{}")):
            self.assertEqual(str(eval_github_expression(assets["env"]["BUILT"], {"needs.publish.outputs.built": built})), expected)
        for results in product(("success", "failure", "cancelled", "skipped"), repeat=3):
            with self.subTest(results=results):
                required, verdict, publish = results
                context = {f"needs.{name}.result": result
                           for name, result in zip(("required", "verdict", "publish"), results)}
                env = {key: str(eval_github_expression(value, context)) for key, value in step["env"].items()}
                run = subprocess.run([linux_bash(), "-c", step["run"]], env=env, capture_output=True, text=True)
                ready = required == verdict == "success" and publish in ("success", "skipped")
                self.assertEqual(run.returncode == 0, ready, run.stderr)

    def test_main_deploy_ready_is_downstream_only(self):
        gates = {"main-deploy-ready", "linux-deploy-ready"}
        for gate_job in gates:
            self.assertEqual(self.jobs[gate_job]["permissions"],
                             {"contents": "read", "actions": "read", "checks": "read"})
        graph = TopologicalSorter()
        for name, job in self.jobs.items():
            needs = job.get("needs", [])
            graph.add(name, *([needs] if isinstance(needs, str) else needs))
        self.assertEqual(len(list(graph.static_order())), len(self.jobs))
        for name, job in self.jobs.items():
            self.assertTrue(gates.isdisjoint(job.get("needs", [])), name)

    def test_every_check_job_runs_exactly_when_selected(self):
        self.assertEqual(set(self.jobs) - {"plan", "required", "main-deploy-ready", "linux-deploy-ready",
                                           gate.VERDICT_JOB, gate.ADMISSION_JOB},
                         set(surfaces.CHECK_JOBS) | set(gate.RELEASE_JOBS) | set(gate.APPLE_SIGNING_JOBS))
        for job in surfaces.CHECK_JOBS:
            with self.subTest(job):
                condition = self.jobs[job]["if"]
                self.assertIn(f"contains(fromJSON(needs.plan.outputs.selected || '[]'), '{job}')", condition)
                self.assertIn("needs.plan.outputs.proved != 'true'", condition)

    def test_required_checks_needs_every_upstream_job_and_runs_the_gate(self):
        required = self.jobs["required"]
        self.assertEqual(required["name"], github.CHECK)
        self.assertEqual(required["if"], "always()")
        self.assertEqual(set(required["needs"]),
                         set(self.jobs) - {"required", "main-deploy-ready", "linux-deploy-ready"})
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

    def test_gate_jobs_check_out_without_sparse_checkout(self):
        # A sparse checkout implies --filter=blob:none, whose promisor fetch at checkout time
        # has no retry: one GitHub HTTPS blip then fails the gate.
        for name in ("verdict", "required"):
            for step in self.jobs[name]["steps"]:
                if str(step.get("uses", "")).startswith("actions/checkout@"):
                    self.assertNotIn("sparse-checkout", step.get("with", {}), name)
                    self.assertNotIn("filter", step.get("with", {}), name)

    def test_no_workflow_uses_a_sparse_or_blobless_checkout(self):
        # The same promisor fetch failed conn-server-linux-build.yml's archive checkout (run 50391713552)
        # after ci.yml's gate jobs stopped using it: no checkout in any workflow may be sparse or
        # blob-less. The raw text is checked too, so no other step (a run script) adds one.
        checkouts = 0
        for path in sorted(WORKFLOWS.glob("*.yml")):
            text = path.read_text()
            with self.subTest(path.name):
                self.assertNotIn("sparse-checkout", text)
                self.assertNotIn("blob:none", text)
            for job_name, job in (load(path.name).get("jobs") or {}).items():
                for step in job.get("steps") or []:
                    if str(step.get("uses", "")).startswith("actions/checkout@"):
                        checkouts += 1
                        with self.subTest(path.name, job=job_name):
                            self.assertFalse({"sparse-checkout", "sparse-checkout-cone-mode", "filter"}
                                             & set(step.get("with") or {}))
        self.assertGreater(checkouts, 0)

    def test_plan_and_gate_jobs_retry_checkout_with_backoff(self):
        pinned = "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"
        expected_with = {
            "plan": {"fetch-depth": 2, "persist-credentials": False},
            "admission": {"fetch-depth": 2, "persist-credentials": False},
            "verdict": {"persist-credentials": False},
            "required": {"persist-credentials": False},
        }
        for name, with_ in expected_with.items():
            with self.subTest(job=name):
                steps = self.jobs[name]["steps"]
                checkouts = [i for i, s in enumerate(steps) if str(s.get("uses", "")).startswith("actions/checkout@")]
                self.assertEqual(len(checkouts), 3)
                # The attempts and their waits lead the job, before any step reads the tree.
                self.assertEqual(checkouts, [0, 2, 4])
                ids = [steps[i]["id"] for i in checkouts]
                self.assertEqual(len(set(ids)), 3)
                for i in checkouts:
                    self.assertEqual(steps[i]["uses"], pinned)
                    self.assertEqual(steps[i]["with"], with_)
                    self.assertEqual(steps[i]["timeout-minutes"], 1)
                first, second, third = (steps[i] for i in checkouts)
                self.assertNotIn("if", first)
                self.assertIs(first["continue-on-error"], True)
                self.assertEqual(second["if"], f"steps.{ids[0]}.outcome == 'failure' || steps.{ids[0]}.outcome == 'cancelled'")
                self.assertIs(second["continue-on-error"], True)
                self.assertEqual(third["if"], f"steps.{ids[1]}.outcome == 'failure' || steps.{ids[1]}.outcome == 'cancelled'")
                self.assertNotIn("continue-on-error", third)
                for wait, previous, seconds in ((steps[1], ids[0], 15), (steps[3], ids[1], 30)):
                    self.assertEqual(wait["if"], f"steps.{previous}.outcome == 'failure' || steps.{previous}.outcome == 'cancelled'")
                    self.assertEqual(wait["run"], f"sleep {seconds}")
                    self.assertNotIn("continue-on-error", wait)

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

    def test_screen_helper_runs_the_standalone_package_when_selected(self):
        swift = self.jobs["screen-helpers"]
        self.assertEqual(swift["runs-on"], "xcode-27")
        self.assertEqual(swift["if"], "contains(fromJSON(needs.plan.outputs.selected || '[]'), 'screen-helpers') "
                                      "&& needs.plan.outputs.proved != 'true'")
        self.assertNotIn("strategy", swift)
        for gate_job in ("verdict", "required"):
            self.assertIn("screen-helpers", self.jobs[gate_job]["needs"])
        _, checkout, step = swift["steps"]
        ipc_checkout = next(s for s in load("macos-ipc.yml")["jobs"]["swift"]["steps"] if str(s.get("uses", "")).startswith("actions/checkout@"))
        self.assertEqual(checkout, ipc_checkout)
        self.assertEqual(step["run"], f"swift test --package-path {surfaces.SCREEN_HELPER}")
        self.assertNotIn("if", step)
        for item in (step, swift):
            self.assertNotIn("continue-on-error", item)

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
        swift = {s.get("name"): s for s in load("macos-ipc.yml")["jobs"]["swift"]["steps"] if s.get("name")}
        self.assertEqual(swift["Test OrbitCore and compile the onboarding state"]["run"], "apps/macos/scripts/test-ipc.sh")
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
        # Provider package checks: their offline suites, one process each because both name their module `check`.
        step = steps["Provider package check tests"]
        self.assertEqual(step["if"], "needs.plan.outputs.provider_proofs == 'true'")
        self.assertEqual(step["run"].split("\n")[:2], [
            f"python3 -m unittest discover -s tools/provider-proofs/{name}" for name in ("ai-router-release", "managed-cli")])
        self.assertEqual(self.ci["jobs"]["plan"]["outputs"]["provider_proofs"], "${{ steps.plan.outputs.provider_proofs }}")
        # The live proofs' offline tests, on the same Bun as the live proofs.
        selected_only = "needs.plan.outputs.proofs_offline == 'true'"
        bun, offline = steps["Setup Bun for the offline proof tests"], steps["Offline proof tests"]
        self.assertEqual((bun["if"], offline["if"], offline["run"]), (
            selected_only, selected_only, "bun test ./proofs/offline/\npython3 -m unittest discover -s proofs/offline\n"))
        live = next(s for s in load("proofs-spike.yml")["jobs"]["build"]["steps"] if "setup-bun" in str(s.get("uses")))
        self.assertEqual((bun["uses"], bun["with"]), (live["uses"], live["with"]))
        self.assertEqual(self.ci["jobs"]["plan"]["outputs"]["proofs_offline"], "${{ steps.plan.outputs.proofs_offline }}")
        # Core YAML nightly: clippy in rust-clippy, tests in rust; package steps need packages.
        rust_clippy = {s.get("name"): s for s in self.jobs["rust-clippy"]["steps"]}
        rust = {s.get("name"): s for s in self.jobs["rust"]["steps"]}
        nightly_clippy = rust_clippy["Core YAML nightly updater clippy"]
        nightly_tests = rust["Core YAML nightly updater tests"]
        self.assertIn("cargo clippy --locked -p orbit-core-yaml --features nightly --bin core-yaml-nightly --tests -- -D warnings", nightly_clippy["run"])
        self.assertIn("cargo test --locked -p orbit-core-yaml --features nightly --bin core-yaml-nightly", nightly_tests["run"])
        self.assertNotIn("cargo run", nightly_clippy["run"])
        self.assertNotIn("cargo run", nightly_tests["run"])
        clippy_packages = rust_clippy["Clippy"]
        test_packages = rust["Nextest and doctests"]
        for value, runs in (("true", True), ("false", False), ("", False)):
            self.assertEqual(evaluate(nightly_clippy["if"], {"needs.plan.outputs.core_yaml_nightly": value}), runs)
        for value, runs in ((True, True), (False, False)):
            self.assertEqual(bool(eval_github_expression(nightly_tests["if"], {"matrix.shard.nightly": value})), runs)
        for value, runs in (("orbit-agent", True), ("", False)):
            self.assertEqual(evaluate(clippy_packages["if"], {"needs.plan.outputs.packages": value}), runs)
            self.assertEqual(bool(eval_github_expression(test_packages["if"], {"matrix.shard.packages": value})), runs)
        self.assertEqual(self.ci["jobs"]["plan"]["outputs"]["core_yaml_nightly"], "${{ steps.plan.outputs.core_yaml_nightly }}")
        self.assertEqual(self.ci["jobs"]["plan"]["outputs"]["rust_shards"], "${{ steps.plan.outputs.rust_shards }}")
        self.assertEqual(self.ci["jobs"]["plan"]["outputs"]["nats_shards"], "${{ steps.plan.outputs.nats_shards }}")
        # A selected macos-ipc or tooling job that is missing, skipped, cancelled or failed fails both
        # verdicts, for pull requests and merge groups alike; only success passes.
        for selected in (["macos-ipc"], ["screen-helpers"], ["tooling"], ["rust"]):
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

    def test_tooling_runs_the_static_hub_inventory_apart_from_its_own_checks(self):
        from test_publishing import evaluate
        tooling = self.jobs["tooling"]
        steps = {s.get("name"): s for s in tooling["steps"]}
        # Its own checks run when they did before; the inventory only when planned.
        for name in ("Install actionlint", "Lint every workflow", "Monorepo checks"):
            for value, runs in (("true", True), ("false", False), ("", False)):
                self.assertEqual(evaluate(steps[name]["if"], {"needs.plan.outputs.tooling_checks": value}), runs, name)
        yaml_step = steps["Ensure PyYAML is available for the provider checks"]
        inventory = steps["Hub inventory, callers and gate test names (static)"]
        names = list(steps)
        provider = steps["Provider package check tests"]
        self.assertLess(names.index(yaml_step["name"]), names.index(provider["name"]))
        for value, runs in (("true", True), ("false", False), ("", False)):
            on = {"needs.plan.outputs.hub_inventory": value, "needs.plan.outputs.provider_proofs": "false"}
            self.assertEqual((evaluate(yaml_step["if"], on), evaluate(inventory["if"], on)), (False, runs))
            on = {"needs.plan.outputs.hub_inventory": "false", "needs.plan.outputs.provider_proofs": value}
            self.assertEqual((evaluate(yaml_step["if"], on), evaluate(provider["if"], on)), (runs, runs))
        run = inventory["run"]
        for command in ("python3 -I contracts/hub-inventory/callers.py check",
                        "python3 -I contracts/hub_inventory.py check --require-callers",
                        "python3 -I tools/ci-plan/gate_names.py check",
                        "python3 -m unittest contracts/test_hub_inventory.py contracts/hub-inventory/test_callers.py contracts/hub-inventory/test_production_hub.py"):
            self.assertIn(command, run)
        self.assertIn("pipefail", run)
        # Static: no build, no catalogue (the API job joins the real one), no network.
        for word in ("cargo", "--catalogue", "curl", "check-hub"):
            self.assertNotIn(word, run)
        for script in ("contracts/hub-inventory/callers.py", "contracts/hub_inventory.py",
                       "tools/ci-plan/gate_names.py", "contracts/test_hub_inventory.py",
                       "contracts/hub-inventory/test_callers.py",
                       "contracts/hub-inventory/test_production_hub.py"):
            self.assertTrue((ROOT / script).exists(), script)
        for output in ("hub_inventory", "tooling_checks"):
            self.assertEqual(self.ci["jobs"]["plan"]["outputs"][output], f"${{{{ steps.plan.outputs.{output} }}}}")
        # The job runs exactly when either is planned: `selected` names tooling for both.
        for inventory_on, checks_on in ((True, False), (False, True), (True, True)):
            selection = surfaces.Selection(hub_inventory=inventory_on, tooling=checks_on)
            self.assertIn("tooling", selection.jobs())
            self.assertEqual(selection.conn_jobs()["hub_inventory"], inventory_on)
            self.assertEqual(selection.conn_jobs()["tooling_checks"], checks_on)
        self.assertEqual(surfaces.Selection(provider_proofs=True).jobs(), {"tooling"})
        self.assertNotIn("tooling", surfaces.Selection().jobs())

    def test_tooling_uses_shallow_checkout(self):
        # Routine tooling checks read only the tree (verify-import stays manual), so checkout stays shallow.
        checkout = next(s for s in self.jobs["tooling"]["steps"] if s.get("uses", "").startswith("actions/checkout@"))
        self.assertNotIn("fetch-depth", checkout.get("with", {}))
        self.assertNotIn("verify-import", next(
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
        # Every checked workflow stays secret-free and GitHub-hosted, except the nine reviewed
        # macOS self-hosted opt-ins on orbit-studio behind ORBIT_NICK_CI_ENABLED.
        self.assertIsNone(HOSTED_RUNNER_RE.fullmatch("orbit-mini-vm"))
        self.assertIsNone(HOSTED_RUNNER_RE.fullmatch("orbit-nick"))
        for path in WORKFLOWS.glob("*.yml"):
            if path.name not in {"ci.yml", "apple-signing-inputs.yml", "conn-gpui-checks.yml", "conn-server-checks.yml",
                                 "conn-server-ci.yml", "conn-server-release.yml", "conn-checks.yml",
                                 "conn-ios-checks.yml", "macos-ipc.yml"}:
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

    def test_the_live_nats_tests_run_on_the_pinned_server_only(self):
        pin = re.search(r'NATS_SERVER_VERSION: &str = "([\d.]+)"', (ROOT / "crates/proto/src/nats.rs").read_text())[1]
        self.assertIn(f"NATS={pin} ", (ROOT / "proofs/host/setup-vm.sh").read_text())
        step = next(s for s in self.jobs["nats"]["steps"] if s.get("name") == "Install nats-server")
        self.assertEqual(set(re.findall(r"v(\d+\.\d+\.\d+)", step["run"])), {pin})
        for found, downloads in ((pin, False), ("2.15.1", True), (None, True)):
            with self.subTest(found=found), tempfile.TemporaryDirectory() as folder:
                stubs = {"curl": "echo asked >>curl.log; exit 7"}
                if found:
                    stubs["nats-server"] = f"echo 'nats-server: v{found}'"
                for name, source in stubs.items():
                    (Path(folder) / name).write_text(f"#!/bin/sh\n{source}\n")
                    (Path(folder) / name).chmod(0o755)
                env = {"PATH": f"{folder}:/usr/bin:/bin", "GITHUB_ENV": f"{folder}/env"}
                result = subprocess.run([linux_bash(), "-e", "-c", step["run"]], cwd=folder, env=env, capture_output=True, check=False)
                self.assertEqual(result.returncode != 0, downloads, result.stderr)
                self.assertEqual((Path(folder) / "curl.log").exists(), downloads)
                self.assertEqual((Path(folder) / "env").exists(), not downloads)

    def test_the_proof_machines_are_reached_only_by_two_authors(self):
        workflow = load("proofs-spike.yml")
        self.assertEqual(set(workflow["on"]), {"pull_request", "workflow_dispatch"})
        # On any other action the sender is not the one who offers the code, and the machine refuses it.
        self.assertEqual(workflow["on"]["pull_request"]["types"], ["opened", "synchronize"])
        self.assertEqual(workflow["permissions"], {"contents": "read"})
        self.assertFalse(workflow["concurrency"]["cancel-in-progress"])
        text = (WORKFLOWS / "proofs-spike.yml").read_text()
        self.assertNotIn("secrets.", text)
        jobs = workflow["jobs"]
        self.assertEqual({name: job["runs-on"] for name, job in jobs.items()},
                         {"build": "ubuntu-24.04", "proof": ["self-hosted", "orbit-proof"]})
        self.assertEqual(jobs["proof"]["strategy"], {"fail-fast": False, "matrix": {"shard": [1, 2]}})
        self.assertNotIn("permissions", jobs["build"] | jobs["proof"])
        self.assertEqual(jobs["build"]["if"], jobs["proof"]["if"])
        # The machine's user has no such right.
        self.assertFalse([step for step in jobs["proof"]["steps"] if "sudo" in step.get("run", "")])
        # No other workflow names the machines.
        for path in WORKFLOWS.glob("*.yml"):
            if path.name != "proofs-spike.yml":
                self.assertNotIn("orbit-proof", path.read_text(), path.name)

        nckrtl = {"type": "User", "login": "nckrtl", "id": 18613261}
        tasks = {"type": "Bot", "login": "orbit-nckrtl[bot]", "id": 331678173}
        member = {"type": "User", "login": "member", "id": 4242}
        dependabot = {"type": "Bot", "login": "dependabot[bot]", "id": 49699333}

        def run(event="pull_request", author=nckrtl, actor=nckrtl, again=None, head="hardimpactdev/orbit", **change):
            pull = {"head.repo.full_name": head, "author_association": "OWNER", **{f"user.{k}": v for k, v in author.items()}}
            return {
                "vars.ORBIT_PROOF_CI_ENABLED": "true",
                "github.repository": "hardimpactdev/orbit",
                "github.event_name": event,
                "github.actor": actor["login"],
                "github.actor_id": str(actor["id"]),
                "github.triggering_actor": (again or actor)["login"],
                **{f"github.event.sender.{k}": v for k, v in actor.items()},
                **({f"github.event.pull_request.{k}": v for k, v in pull.items()} if event.startswith("pull") else {}),
            } | {k.replace("__", "."): v for k, v in change.items()}

        allowed = {
            "nckrtl's pull request": run(),
            "a task's pull request": run(author=tasks, actor=tasks),
            "nckrtl pushes to a task's pull request": run(author=tasks),
            "a task pushes to nckrtl's pull request": run(actor=tasks),
            "nckrtl runs a task's job again": run(author=tasks, actor=tasks, again=nckrtl),
            "nckrtl starts it by hand": run("workflow_dispatch"),
        }
        refused = {
            "the variable is off": run(vars__ORBIT_PROOF_CI_ENABLED="false"),
            "the variable is missing": run(vars__ORBIT_PROOF_CI_ENABLED=None),
            "the variable is off for a manual run": run("workflow_dispatch", vars__ORBIT_PROOF_CI_ENABLED="false"),
            "the variable is off for a task": run(author=tasks, actor=tasks, vars__ORBIT_PROOF_CI_ENABLED=""),
            "nckrtl's fork": run(head="nckrtl/orbit"),
            "an outsider's fork": run(author=member, actor=member, head="member/orbit"),
            "a deleted fork": run(head=None),
            "the workflow in a fork": run(github__repository="nckrtl/orbit"),
            "a manual run in a fork": run("workflow_dispatch", github__repository="nckrtl/orbit"),
            "another bot": run(author=dependabot, actor=dependabot),
            "a member pushes to nckrtl's pull request": run(actor=member),
            "a member pushes to a task's pull request": run(author=tasks, actor=member),
            "a member runs nckrtl's job again": run(again=member),
            "a member runs a task's job again": run(author=tasks, actor=tasks, again=member),
            "a task runs nckrtl's job again": run(again=tasks),
            "a member starts it by hand": run("workflow_dispatch", actor=member),
            "a task starts it by hand": run("workflow_dispatch", actor=tasks),
            "a member starts nckrtl's manual run again": run("workflow_dispatch", again=member),
            "nothing is known": {},
        }
        for association in ("MEMBER", "COLLABORATOR", "OWNER", "CONTRIBUTOR", "NONE"):
            for actor in (member, nckrtl):
                refused[f"{association} pull request sent by {actor['login']}"] = run(
                    author=member, actor=actor, github__event__pull_request__author_association=association)
        for event in ("push", "pull_request_target", "schedule", "merge_group", "workflow_run", "issue_comment", ""):
            refused[f"event {event!r}"] = run(event)
        # One borrowed name or number is never enough.
        for account in (nckrtl, tasks):
            base = run(author=account, actor=account)
            for role in ("github.event.pull_request.user", "github.event.sender"):
                refused[f"{role} id"] = base | {f"{role}.id": 4242}
                refused[f"{role} type of {account['login']}"] = base | {f"{role}.type": "Organization"}
            refused[f"actor id of {account['login']}"] = base | {"github.actor_id": "4242"}
        refused["a bot with nckrtl's id"] = run(github__event__pull_request__user__login="other[bot]")
        refused["another login with the task bot's id"] = run(author=tasks | {"login": "other[bot]"}, actor=tasks)
        for name, job in jobs.items():
            for case, context in allowed.items():
                with self.subTest(job=name, allowed=case):
                    self.assertTrue(eval_github_expression(job["if"], context))
            for case, context in refused.items():
                with self.subTest(job=name, refused=case):
                    self.assertFalse(eval_github_expression(job["if"], context))

    def test_signed_builds_run_only_on_labels_the_hub_accepts(self):
        import apple_signing_plan as asp

        # Every build job whose artifact the Hub signs, by the job name the Hub looks up.
        names = {job["name"]: ("ci.yml", key, job) for key, job in self.jobs.items()}
        for key, job in load("apple-signing-inputs.yml")["jobs"].items():
            names[f"{asp.CALLER_JOB_NAME} / {job['name']}"] = ("apple-signing-inputs.yml", key, job)
        signed = [names[spec["build_job"]] for spec in asp.TARGETS.values()]
        self.assertEqual(
            {(workflow, key) for workflow, key, _ in signed},
            {
                ("ci.yml", "release-agent-darwin"),
                ("apple-signing-inputs.yml", "build-conn-server"),
                ("apple-signing-inputs.yml", "build-conn"),
                ("apple-signing-inputs.yml", "build-orbit"),
                ("apple-signing-inputs.yml", "build-remote-control"),
                ("apple-signing-inputs.yml", "build-ios"),
            },
        )
        for workflow, key, job in signed:
            with self.subTest(workflow=workflow, job=key):
                self.assertIsNone(signing_runner_problem(job["runs-on"]))
        # A move to the retired Mini VMs or to a label the Hub does not know is refused.
        for runner in (RETIRED_MINI_VM_RUNS_ON, _self_hosted_mac_runs_on("ORBIT_NICK_CI_ENABLED", "orbit-new"),
                       "orbit-mini-vm", "xcode-28", ["orbit-studio", "orbit-mini-vm"], "${{ inputs.runner }}"):
            with self.subTest(refused=runner):
                self.assertIsNotNone(signing_runner_problem(runner))

    def test_runner_policy_rejects_copied_or_altered_self_hosted_expressions(self):
        self.assertIsNone(HOSTED_RUNNER_RE.fullmatch("orbit-mini-vm"))
        self.assertIsNone(HOSTED_RUNNER_RE.fullmatch("orbit-nick"))
        self.assertIsNone(HOSTED_RUNNER_RE.fullmatch("orbit-linux"))
        self.assertEqual(
            set(REVIEWED_SELF_HOSTED_RUNS_ON),
            {
                ("ci.yml", "macos-agent"),
                ("ci.yml", "release-agent-darwin"),
                ("ci.yml", "release-binaries"),
                ("macos-ipc.yml", "swift"),
                ("conn-gpui-checks.yml", "macos"),
                ("conn-ios-checks.yml", "apple"),
                ("apple-signing-inputs.yml", "build-conn-server"),
                ("apple-signing-inputs.yml", "build-conn"),
                ("apple-signing-inputs.yml", "build-orbit"),
                ("apple-signing-inputs.yml", "build-ios"),
                ("conn-server-release.yml", "macos"),
                ("conn-server-release.yml", "verify-signed"),
            },
        )
        other_targets = (
            ("ci.yml", "plan"),
            ("ci.yml", "lint"),
            ("ci.yml", "verdict"),
            ("ci.yml", "required"),
            ("ci.yml", "publish"),
            ("conn-gpui-checks.yml", "scripts"),
            ("conn-gpui-checks.yml", "checks"),
            ("conn-ios-checks.yml", "checks"),
            ("conn-server-checks.yml", "checks"),
            ("conn-checks.yml", "panels"),
            ("conn-checks.yml", "api-negative"),
            ("conn-checks.yml", "docs"),
            ("conn-checks.yml", "checks"),
            ("apple-signing-inputs.yml", "attest-conn-server"),
            ("apple-signing-inputs.yml", "verify-conn-server"),
            ("apple-signing-inputs.yml", "attest-agent"),
            ("apple-signing-inputs.yml", "verify-agent"),
            ("apple-signing-inputs.yml", "attest-conn"),
            ("apple-signing-inputs.yml", "verify-conn"),
            ("apple-signing-inputs.yml", "attest-orbit"),
            ("apple-signing-inputs.yml", "verify-orbit"),
            ("apple-signing-inputs.yml", "attest-ios"),
            ("apple-signing-inputs.yml", "verify-ios"),
            ("conn-server-release.yml", "gate"),
            ("conn-server-release.yml", "linux"),
            ("conn-server-release.yml", "attest"),
            ("conn-server-release.yml", "draft"),
            ("conn-server-release.yml", "signed-intake"),
            ("conn-server-release.yml", "attest-release"),
            ("conn-server-release.yml", "publish"),
        )
        for (wf_name, job_name), expected_expr in REVIEWED_PR_SELF_HOSTED_RUNS_ON.items():
            is_linux = "'orbit-linux'" in expected_expr
            is_studio = "'orbit-studio'" in expected_expr
            flag_var = "ORBIT_LINUX_CI_ENABLED" if is_linux else "ORBIT_NICK_CI_ENABLED"
            other_flag_var = "ORBIT_NICK_CI_ENABLED" if is_linux else "ORBIT_MINI_VM_ENABLED"
            runner_label = "orbit-linux" if is_linux else ("orbit-studio" if is_studio else "orbit-nick")
            other_runner_label = "orbit-nick" if is_linux else "orbit-mini-vm"
            self.assertIsNone(runner_policy_problem(wf_name, job_name, expected_expr))
            # Never derive runner labels directly from caller inputs or upstream job outputs:
            # orbit-nick stays strictly static; orbit-linux only narrows the literal label via
            # an explicit `== 'orbit-linux'` lease predicate alongside the full trust condition.
            if not is_linux:
                self.assertNotIn("inputs.", expected_expr)
                self.assertNotIn("needs.", expected_expr)
            else:
                self.assertTrue(expected_expr.endswith("&& 'orbit-linux' || 'ubuntu-24.04' }}"))
            # Copying the exact expression to any unapproved job or swapping runner expressions fails.
            for other_wf, other_job in other_targets:
                with self.subTest(source=(wf_name, job_name), target=(other_wf, other_job)):
                    self.assertIsNotNone(runner_policy_problem(other_wf, other_job, expected_expr))
            for (other_wf, other_job), other_expr in REVIEWED_SELF_HOSTED_RUNS_ON.items():
                if other_expr == expected_expr:
                    continue
                with self.subTest(source=(wf_name, job_name), swap=(other_wf, other_job)):
                    self.assertIsNotNone(runner_policy_problem(other_wf, other_job, expected_expr))
            # Raw custom label, self-hosted arrays, arbitrary vars.*, or any altered expression fail.
            mutants = [
                "orbit-mini-vm",
                ["orbit-mini-vm"],
                ["self-hosted", "orbit-mini-vm"],
                "orbit-nick",
                ["orbit-nick"],
                ["self-hosted", "orbit-nick"],
                "${{ vars.ORBIT_MINI_VM_RUNNER }}",
                RETIRED_MINI_VM_RUNS_ON,
                "${{ inputs.runner }}",
                "${{ needs.plan.outputs.runner }}",
                expected_expr.replace(f"vars.{flag_var} == 'true' && ", ""),
                expected_expr.replace(flag_var, other_flag_var),
                expected_expr.replace("hardimpactdev/orbit", "other-org/orbit"),
                expected_expr.replace("&& !endsWith(github.actor, '[bot]') ", ""),
                expected_expr.replace(
                    "|| github.event.pull_request.author_association == 'COLLABORATOR'",
                    "|| github.event.pull_request.author_association == 'CONTRIBUTOR'",
                ),
                expected_expr.replace(" && github.actor_id == '18613261'", ""),
                expected_expr.replace(" && github.triggering_actor == github.actor", ""),
                expected_expr.replace("github.event.pull_request.user.id == 18613261 && ", ""),
                expected_expr.replace("18613261", "99999999"),
                expected_expr.replace(
                    "github.event.pull_request.user.id == 18613261 && github.actor_id == '18613261' && github.triggering_actor == github.actor",
                    "github.event.pull_request.user.login == github.actor && github.triggering_actor == github.actor",
                ),
                expected_expr.replace(
                    "&& github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit' ",
                    "",
                    1,
                ),
                expected_expr.replace(
                    "|| (github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit' && ((github.event.pull_request.user.type == 'Bot'",
                    "|| (github.event_name == 'pull_request' && ((github.event.pull_request.user.type == 'Bot'",
                ),
                expected_expr.replace(
                    "|| (github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit' && ((github.event.pull_request.user.type == 'Bot'",
                    "|| ((github.event_name == 'pull_request' || github.event_name == 'push') && github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit' && ((github.event.pull_request.user.type == 'Bot'",
                ),
                expected_expr.replace("github.event.pull_request.user.type == 'Bot' && ", ""),
                expected_expr.replace("&& github.event.pull_request.user.login == 'orbit-nckrtl[bot]' ", ""),
                expected_expr.replace(" && github.event.pull_request.user.id == 331678173", ""),
                expected_expr.replace("github.actor == 'orbit-nckrtl[bot]' && ", ""),
                expected_expr.replace("&& github.actor_id == '331678173' ", ""),
                expected_expr.replace("&& (github.triggering_actor == 'orbit-nckrtl[bot]' || github.triggering_actor == 'nckrtl') ", ""),
                expected_expr.replace("&& github.event.sender.type == 'Bot' && github.event.sender.login == 'orbit-nckrtl[bot]' ", "&& github.event.sender.login == 'orbit-nckrtl[bot]' "),
                expected_expr.replace("&& github.event.sender.login == 'orbit-nckrtl[bot]' ", ""),
                expected_expr.replace(" && github.event.sender.id == 331678173", ""),
                expected_expr.replace("331678173", "5011494"),
                expected_expr.replace("331678173", "164772419"),
                expected_expr.replace("orbit-nckrtl[bot]", "dependabot[bot]"),
                # Merge-queue bot push & merge_group mutants
                expected_expr.replace(
                    "|| (github.event_name == 'push' && github.ref == 'refs/heads/main' && github.actor == 'github-merge-queue[bot]'",
                    "|| ((github.event_name == 'push' || github.event_name == 'merge_group') && github.ref == 'refs/heads/main' && github.actor == 'github-merge-queue[bot]'",
                ),
                expected_expr.replace(
                    "|| (github.event_name == 'push' && github.ref == 'refs/heads/main' && github.actor == 'github-merge-queue[bot]'",
                    "|| (github.event_name == 'push' && github.actor == 'github-merge-queue[bot]'",
                ),
                expected_expr.replace(
                    "|| (github.event_name == 'merge_group' && startsWith(github.ref, 'refs/heads/gh-readonly-queue/main/pr-') && github.actor_id == '18613261')",
                    "|| (github.event_name == 'merge_group' && startsWith(github.ref, 'refs/heads/gh-readonly-queue/main/pr-'))",
                ),
                expected_expr.replace(
                    "|| (github.event_name == 'merge_group' && startsWith(github.ref, 'refs/heads/gh-readonly-queue/main/pr-') && github.actor_id == '18613261')",
                    "|| (github.event_name == 'merge_group' && github.actor_id == '18613261')",
                ),
                expected_expr.replace(
                    "|| (github.event_name == 'merge_group' && startsWith(github.ref, 'refs/heads/gh-readonly-queue/main/pr-') && github.actor == 'orbit-nckrtl[bot]'",
                    "|| (github.event_name == 'merge_group' && github.actor == 'orbit-nckrtl[bot]'",
                ),
                expected_expr.replace("&& github.actor == 'github-merge-queue[bot]' ", ""),
                expected_expr.replace("&& github.actor_id == '118344674' ", ""),
                expected_expr.replace("&& (github.triggering_actor == 'github-merge-queue[bot]' || github.triggering_actor == 'nckrtl') ", ""),
                expected_expr.replace("|| github.triggering_actor == 'nckrtl'", "|| github.triggering_actor == 'other-user'"),
                expected_expr.replace("|| github.triggering_actor == 'nckrtl'", "|| github.triggering_actor != ''"),
                expected_expr.replace("|| github.triggering_actor == 'nckrtl'", "|| !endsWith(github.triggering_actor, '[bot]')"),
                expected_expr.replace("&& github.event.sender.type == 'Bot' && github.event.sender.login == 'github-merge-queue[bot]' ", "&& github.event.sender.login == 'github-merge-queue[bot]' "),
                expected_expr.replace("&& github.event.sender.login == 'github-merge-queue[bot]' ", ""),
                expected_expr.replace(" && github.event.sender.id == 118344674", ""),
                expected_expr.replace("118344674", "118344675"),
                expected_expr.replace("github-merge-queue[bot]", "github-actions[bot]"),
                expected_expr.replace("github.event_name == 'push'", "(github.event_name == 'push' || github.event_name == 'merge_group')"),
                expected_expr.replace("github.event_name == 'push'", "(github.event_name == 'push' || github.event_name == 'workflow_dispatch')"),
                expected_expr.replace(f"'{runner_label}'", f"'{other_runner_label}'"),
                expected_expr.replace(f"'{runner_label}'", "'self-hosted'"),
            ]
            for bad in mutants:
                with self.subTest(workflow=wf_name, job=job_name, bad=bad):
                    self.assertNotEqual(bad, expected_expr)
                    self.assertIsNotNone(runner_policy_problem(wf_name, job_name, bad))

        for (wf_name, job_name), expected_expr in REVIEWED_RELEASE_SELF_HOSTED_RUNS_ON.items():
            self.assertIsNone(runner_policy_problem(wf_name, job_name, expected_expr))
            self.assertNotIn("inputs.", expected_expr)
            self.assertNotIn("needs.", expected_expr)
            for other_wf, other_job in other_targets:
                with self.subTest(source=(wf_name, job_name), target=(other_wf, other_job)):
                    self.assertIsNotNone(runner_policy_problem(other_wf, other_job, expected_expr))
            for other_wf, other_job in REVIEWED_PR_SELF_HOSTED_RUNS_ON:
                with self.subTest(source=(wf_name, job_name), swap=(other_wf, other_job)):
                    self.assertIsNotNone(runner_policy_problem(other_wf, other_job, expected_expr))
            mutants = [
                "orbit-nick",
                ["orbit-nick"],
                ["self-hosted", "orbit-nick"],
                ORBIT_NICK_RUNS_ON,
                expected_expr.replace("vars.ORBIT_NICK_CI_ENABLED == 'true' && ", ""),
                expected_expr.replace("hardimpactdev/orbit", "other-org/orbit"),
                expected_expr.replace("&& !endsWith(github.actor, '[bot]') ", ""),
                expected_expr.replace("&& github.actor_id == '18613261' ", ""),
                expected_expr.replace("&& github.triggering_actor == github.actor ", ""),
                expected_expr.replace("&& github.event.sender.type == 'User' ", ""),
                expected_expr.replace(" && github.event.sender.id == 18613261", ""),
                expected_expr.replace("18613261", "99999999"),
                expected_expr.replace("&& github.actor_id == '331678173' ", ""),
                expected_expr.replace("&& github.triggering_actor == 'orbit-nckrtl[bot]' ", ""),
                expected_expr.replace("&& github.event.sender.type == 'Bot' ", ""),
                expected_expr.replace("&& github.event.sender.login == 'orbit-nckrtl[bot]' ", ""),
                expected_expr.replace(" && github.event.sender.id == 331678173", ""),
                expected_expr.replace("331678173", "5011494"),
                expected_expr.replace("331678173", "164772419"),
                expected_expr.replace("orbit-nckrtl[bot]", "dependabot[bot]"),
                expected_expr.replace("&& github.ref_type == 'tag' ", ""),
                expected_expr.replace("&& startsWith(github.ref, 'refs/tags/conn-server-v')", ""),
                expected_expr.replace("'orbit-nick'", "'self-hosted'"),
            ]
            for bad in mutants:
                with self.subTest(workflow=wf_name, job=job_name, bad=bad):
                    self.assertNotEqual(bad, expected_expr)
                    self.assertIsNotNone(runner_policy_problem(wf_name, job_name, bad))

    def test_self_hosted_routing_positive_and_negative(self):
        # Python and Conn release-lib policy constants stay identical.
        release_lib = (ROOT / "conn/apps/server/tools/release/release-lib.mjs").read_text()
        trust_match = re.search(r"const SELF_HOSTED_TRUST_CONDITION =\s*((?:\s*\"[^\"]*\"\s*\+?\s*)+);", release_lib)
        self.assertIsNotNone(trust_match, "SELF_HOSTED_TRUST_CONDITION not found in release-lib.mjs")
        js_trust = "".join(re.findall(r'"([^"]*)"', trust_match.group(1)))
        self.assertEqual(js_trust, SELF_HOSTED_TRUST_CONDITION)
        rel_trust_match = re.search(
            r"const RELEASE_SELF_HOSTED_TRUST_CONDITION =\s*((?:\s*\"[^\"]*\"\s*\+?\s*)+);",
            release_lib,
        )
        self.assertIsNotNone(rel_trust_match, "RELEASE_SELF_HOSTED_TRUST_CONDITION not found in release-lib.mjs")
        js_rel_trust = "".join(re.findall(r'"([^"]*)"', rel_trust_match.group(1)))
        self.assertEqual(js_rel_trust, RELEASE_SELF_HOSTED_TRUST_CONDITION)
        main_rel_trust_match = re.search(
            r"const MAIN_LINUX_RELEASE_TRUST_CONDITION =\s*((?:\s*\"[^\"]*\"\s*\+?\s*)+);",
            release_lib,
        )
        self.assertIsNotNone(main_rel_trust_match, "MAIN_LINUX_RELEASE_TRUST_CONDITION not found in release-lib.mjs")
        js_main_rel_trust = "".join(re.findall(r'"([^"]*)"', main_rel_trust_match.group(1)))
        self.assertEqual(js_main_rel_trust, MAIN_LINUX_RELEASE_TRUST_CONDITION)
        if shutil.which("node"):
            import json
            out = subprocess.check_output(
                [
                    "node",
                    "--input-type=module",
                    "-e",
                    "import * as R from './conn/apps/server/tools/release/release-lib.mjs';"
                    "console.log(JSON.stringify([...R.REVIEWED_PR_SELF_HOSTED_RUNS_ON, ...R.REVIEWED_MAIN_LINUX_RELEASE_RUNS_ON, ...R.REVIEWED_RELEASE_SELF_HOSTED_RUNS_ON]));",
                ],
                cwd=ROOT,
                text=True,
            )
            js_reviewed = {
                (Path(entry["workflow"]).name, entry["job"]): entry["runsOn"]
                for entry in json.loads(out)
            }
            self.assertEqual(js_reviewed, REVIEWED_SELF_HOSTED_RUNS_ON)

        # Main-only Linux release builder (`release-binaries`) runs on `orbit-linux-release` ONLY
        # for trusted pushes to refs/heads/main on hardimpactdev/orbit; PRs & merge_group fall back.
        rel_expr = load("ci.yml")["jobs"]["release-binaries"]["runs-on"]
        self.assertEqual(rel_expr, ORBIT_LINUX_RELEASE_RUNS_ON)
        rel_human_push = {
            "vars.ORBIT_LINUX_RELEASE_CI_ENABLED": "true",
            "github.repository": "hardimpactdev/orbit",
            "github.event_name": "push",
            "github.ref": "refs/heads/main",
            "github.actor": "nckrtl",
            "github.triggering_actor": "nckrtl",
            "github.event.sender.type": "User",
        }
        rel_mq_push = {
            "vars.ORBIT_LINUX_RELEASE_CI_ENABLED": "true",
            "github.repository": "hardimpactdev/orbit",
            "github.event_name": "push",
            "github.ref": "refs/heads/main",
            "github.actor": "github-merge-queue[bot]",
            "github.actor_id": "118344674",
            "github.triggering_actor": "github-merge-queue[bot]",
            "github.event.sender.type": "Bot",
            "github.event.sender.login": "github-merge-queue[bot]",
            "github.event.sender.id": 118344674,
        }
        self.assertEqual(str(eval_github_expression(rel_expr, rel_human_push)), "orbit-linux-release")
        self.assertEqual(str(eval_github_expression(rel_expr, rel_mq_push)), "orbit-linux-release")
        self.assertEqual(str(eval_github_expression(rel_expr, rel_mq_push | {"github.triggering_actor": "nckrtl"})), "orbit-linux-release")
        for bad_label, bad_ctx in [
            ("flag off", rel_human_push | {"vars.ORBIT_LINUX_RELEASE_CI_ENABLED": "false"}),
            ("pull_request", rel_human_push | {"github.event_name": "pull_request"}),
            ("merge_group", rel_human_push | {"github.event_name": "merge_group", "github.ref": "refs/heads/gh-readonly-queue/main/pr-1"}),
            ("feature branch push", rel_human_push | {"github.ref": "refs/heads/feature"}),
            ("other repo", rel_human_push | {"github.repository": "other/orbit"}),
            ("bot user push", rel_human_push | {"github.actor": "dependabot[bot]", "github.triggering_actor": "dependabot[bot]"}),
            ("wrong mq id", rel_mq_push | {"github.actor_id": "99999999"}),
        ]:
            self.assertEqual(str(eval_github_expression(rel_expr, bad_ctx)), "ubuntu-24.04", bad_label)

        job_specs = (
            ("ci.yml", "macos-agent", "ORBIT_NICK_CI_ENABLED", "orbit-studio", "xcode-27", False, {}),
            ("ci.yml", "release-agent-darwin", "ORBIT_NICK_CI_ENABLED", "orbit-studio", "xcode-27", False, {}),
            ("macos-ipc.yml", "swift", "ORBIT_NICK_CI_ENABLED", "orbit-studio", "xcode-27", False, {}),
            ("conn-gpui-checks.yml", "macos", "ORBIT_NICK_CI_ENABLED", "orbit-studio", "xcode-27", True, {}),
            ("conn-ios-checks.yml", "apple", "ORBIT_NICK_CI_ENABLED", "orbit-studio", "xcode-27", True, {}),
            ("apple-signing-inputs.yml", "build-conn-server", "ORBIT_NICK_CI_ENABLED", "orbit-studio", "xcode-27", False, {}),
            ("apple-signing-inputs.yml", "build-conn", "ORBIT_NICK_CI_ENABLED", "orbit-studio", "xcode-27", False, {}),
            ("apple-signing-inputs.yml", "build-orbit", "ORBIT_NICK_CI_ENABLED", "orbit-studio", "xcode-27", False, {}),
            ("apple-signing-inputs.yml", "build-ios", "ORBIT_NICK_CI_ENABLED", "orbit-studio", "xcode-27", False, {}),
        )

        # Compare the source before YAML folds whitespace (one canonical block per target runner).
        blocks_by_runner = {}
        for wf_name, job_name, flag_var, target_runner, fallback_runner, has_full_diag, lease_ctx in job_specs:
            source = (WORKFLOWS / wf_name).read_bytes().split(f"\n  {job_name}:\n".encode(), 1)[1]
            block = re.search(rb"^    runs-on: >-\n(?:      .+\n)+", source, re.MULTILINE)
            self.assertIsNotNone(block, (wf_name, job_name))
            blocks_by_runner.setdefault(target_runner, set()).add(block[0])
            self.assertEqual(len(blocks_by_runner[target_runner]), 1, (wf_name, job_name))

            job = load(wf_name)["jobs"][job_name]
            expr = job["runs-on"]
            self.assertEqual(expr, REVIEWED_SELF_HOSTED_RUNS_ON[(wf_name, job_name)], (wf_name, job_name))
            flag_key = f"vars.{flag_var}"

            pr_base = {
                **lease_ctx,
                flag_key: "true",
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
                **lease_ctx,
                flag_key: "true",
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
            owner_bot_pr_rerun = official_app_bot_pr | {"github.triggering_actor": "nckrtl"}
            push_base = {
                **lease_ctx,
                flag_key: "true",
                "github.repository": "hardimpactdev/orbit",
                "github.event_name": "push",
                "github.ref": "refs/heads/main",
                "github.actor": "maintainer",
                "github.actor_id": "42424242",
                "github.triggering_actor": "maintainer",
                "github.event.sender.type": "User",
            }
            merge_queue_bot_push = {
                **lease_ctx,
                flag_key: "true",
                "github.repository": "hardimpactdev/orbit",
                "github.event_name": "push",
                "github.ref": "refs/heads/main",
                "github.actor": "github-merge-queue[bot]",
                "github.actor_id": "118344674",
                "github.triggering_actor": "github-merge-queue[bot]",
                "github.event.sender.type": "Bot",
                "github.event.sender.login": "github-merge-queue[bot]",
                "github.event.sender.id": 118344674,
            }

            with self.subTest(workflow=wf_name, job=job_name):
                if lease_ctx:
                    overflow_ctx = {k: ("ubuntu-24.04" if k != "matrix.group" else v) for k, v in lease_ctx.items()}
                    self.assertEqual(eval_github_expression(expr, pr_base | overflow_ctx), fallback_runner)
                    self.assertEqual(eval_github_expression(expr, {k: v for k, v in pr_base.items() if k not in lease_ctx}), fallback_runner)
                # Positive cases -> target_runner
                for association in ("OWNER", "MEMBER", "COLLABORATOR"):
                    ctx = pr_base | {"github.event.pull_request.author_association": association}
                    self.assertEqual(str(eval_github_expression(expr, ctx)), target_runner, association)
                for association in ("NONE", "CONTRIBUTOR", "FIRST_TIME_CONTRIBUTOR"):
                    ctx = verified_id_pr | {"github.event.pull_request.author_association": association}
                    self.assertEqual(str(eval_github_expression(expr, ctx)), target_runner, f"verified id {association}")
                self.assertEqual(
                    str(eval_github_expression(
                        expr,
                        {k: v for k, v in verified_id_pr.items() if k != "github.event.pull_request.author_association"},
                    )),
                    target_runner,
                )
                self.assertEqual(
                    str(eval_github_expression(expr, verified_id_pr | {"github.triggering_actor": "VERIFIED-HUMAN"})),
                    target_runner,
                )
                for association in ("CONTRIBUTOR", "NONE", "FIRST_TIME_CONTRIBUTOR"):
                    ctx = official_app_bot_pr | {"github.event.pull_request.author_association": association}
                    self.assertEqual(str(eval_github_expression(expr, ctx)), target_runner, f"official app bot {association}")
                self.assertEqual(
                    str(eval_github_expression(
                        expr,
                        {k: v for k, v in official_app_bot_pr.items() if k != "github.event.pull_request.author_association"},
                    )),
                    target_runner,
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
                    target_runner,
                )
                self.assertEqual(str(eval_github_expression(expr, owner_bot_pr_rerun)), target_runner)
                self.assertEqual(
                    str(eval_github_expression(expr, official_app_bot_pr | {"github.triggering_actor": "NCKRTL"})),
                    target_runner,
                )
                # Mixed owner (18613261) / official app bot (331678173) same-repo PR pairings -> target_runner
                self.assertEqual(
                    str(eval_github_expression(expr, official_app_bot_pr | {
                        "github.actor": "nckrtl",
                        "github.actor_id": "18613261",
                        "github.triggering_actor": "nckrtl",
                        "github.event.sender.type": "User",
                        "github.event.sender.login": "nckrtl",
                        "github.event.sender.id": 18613261,
                    })),
                    target_runner,
                )
                self.assertEqual(
                    str(eval_github_expression(expr, verified_id_pr | {
                        "github.actor": "orbit-nckrtl[bot]",
                        "github.actor_id": "331678173",
                        "github.triggering_actor": "orbit-nckrtl[bot]",
                        "github.event.sender.type": "Bot",
                        "github.event.sender.login": "orbit-nckrtl[bot]",
                        "github.event.sender.id": 331678173,
                    })),
                    target_runner,
                )
                self.assertEqual(
                    str(eval_github_expression(expr, verified_id_pr | {
                        "github.actor": "orbit-nckrtl[bot]",
                        "github.actor_id": "331678173",
                        "github.triggering_actor": "nckrtl",
                        "github.event.sender.type": "Bot",
                        "github.event.sender.login": "orbit-nckrtl[bot]",
                        "github.event.sender.id": 331678173,
                    })),
                    target_runner,
                )
                self.assertEqual(str(eval_github_expression(expr, push_base)), target_runner)
                self.assertEqual(str(eval_github_expression(expr, merge_queue_bot_push)), target_runner)
                # Verified owner / merge-queue-bot / orbit-nckrtl[bot] merge_group on main queue ref -> target_runner
                self.assertEqual(
                    str(eval_github_expression(expr, push_base | {
                        "github.event_name": "merge_group",
                        "github.ref": "refs/heads/gh-readonly-queue/main/pr-1",
                        "github.actor": "nckrtl",
                        "github.actor_id": "18613261",
                        "github.triggering_actor": "nckrtl",
                    })),
                    target_runner,
                )
                self.assertEqual(
                    str(eval_github_expression(expr, official_app_bot_pr | {
                        "github.event_name": "merge_group",
                        "github.ref": "refs/heads/gh-readonly-queue/main/pr-1",
                    })),
                    target_runner,
                )
                self.assertEqual(
                    str(eval_github_expression(expr, merge_queue_bot_push | {"github.triggering_actor": "nckrtl"})),
                    target_runner,
                )
                self.assertEqual(
                    str(eval_github_expression(expr, merge_queue_bot_push | {"github.triggering_actor": "NCKRTL"})),
                    target_runner,
                )
                self.assertEqual(
                    str(eval_github_expression(
                        expr,
                        merge_queue_bot_push | {
                            "github.actor": "GITHUB-MERGE-QUEUE[BOT]",
                            "github.triggering_actor": "GitHub-Merge-Queue[bot]",
                            "github.event.sender.login": "GITHUB-MERGE-QUEUE[BOT]",
                        },
                    )),
                    target_runner,
                )

                # Negative cases -> hosted fallback
                other_flag_key = "vars.ORBIT_MINI_VM_ENABLED"
                negatives = [
                    ("flag missing (PR)", {k: v for k, v in pr_base.items() if k != flag_key}),
                    ("flag empty (PR)", pr_base | {flag_key: ""}),
                    ("flag false (PR)", pr_base | {flag_key: "false"}),
                    ("flag 1 (PR)", pr_base | {flag_key: "1"}),
                    ("only other runner flag set (PR)", {k: v for k, v in pr_base.items() if k != flag_key} | {other_flag_key: "true"}),
                    ("flag false (verified id PR)", verified_id_pr | {flag_key: "false"}),
                    ("flag missing (verified id PR)", {k: v for k, v in verified_id_pr.items() if k != flag_key}),
                    ("flag false (push)", push_base | {flag_key: "false"}),
                    ("flag missing (push)", {k: v for k, v in push_base.items() if k != flag_key}),
                    ("flag false (merge queue push)", merge_queue_bot_push | {flag_key: "false"}),
                    ("flag missing (merge queue push)", {k: v for k, v in merge_queue_bot_push.items() if k != flag_key}),
                    ("alternate repo (PR)", pr_base | {
                        "github.repository": "other-org/orbit",
                        "github.event.pull_request.head.repo.full_name": "other-org/orbit",
                    }),
                    ("alternate repo (verified id PR)", verified_id_pr | {
                        "github.repository": "other-org/orbit",
                        "github.event.pull_request.head.repo.full_name": "other-org/orbit",
                    }),
                    ("alternate repo (push)", push_base | {"github.repository": "other-org/orbit"}),
                    ("alternate repo (merge queue push)", merge_queue_bot_push | {"github.repository": "other-org/orbit"}),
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
                    ("merge_group non-owner human", push_base | {
                        "github.event_name": "merge_group",
                        "github.ref": "refs/heads/gh-readonly-queue/main/pr-1",
                    }),
                    ("merge_group github-merge-queue[bot] queue ref", merge_queue_bot_push | {
                        "github.event_name": "merge_group",
                        "github.ref": "refs/heads/gh-readonly-queue/main/pr-1",
                    }),
                    ("merge_group github-merge-queue[bot] non-main queue ref", merge_queue_bot_push | {
                        "github.event_name": "merge_group",
                        "github.ref": "refs/heads/gh-readonly-queue/other/pr-1",
                    }),
                    ("merge_group owner sub-branch main/x queue ref", push_base | {
                        "github.event_name": "merge_group",
                        "github.actor_id": "18613261",
                        "github.ref": "refs/heads/gh-readonly-queue/main/branch/pr-1",
                    }),
                    ("merge_group github-merge-queue[bot] main ref", merge_queue_bot_push | {
                        "github.event_name": "merge_group",
                    }),
                    ("merge queue bot PR", merge_queue_bot_push | {
                        "github.event_name": "pull_request",
                        "github.event.pull_request.head.repo.full_name": "hardimpactdev/orbit",
                        "github.event.pull_request.user.type": "Bot",
                        "github.event.pull_request.user.login": "github-merge-queue[bot]",
                        "github.event.pull_request.user.id": 118344674,
                    }),
                    ("merge queue bot workflow_dispatch", merge_queue_bot_push | {"github.event_name": "workflow_dispatch"}),
                    ("merge queue bot pull_request_target", merge_queue_bot_push | {"github.event_name": "pull_request_target"}),
                    ("merge queue bot schedule", merge_queue_bot_push | {"github.event_name": "schedule"}),
                    ("merge queue bot push to feature branch", merge_queue_bot_push | {"github.ref": "refs/heads/feature"}),
                    ("merge queue bot push to readonly queue branch", merge_queue_bot_push | {
                        "github.ref": "refs/heads/gh-readonly-queue/main/pr-1",
                    }),
                    ("merge queue bot push tag", merge_queue_bot_push | {"github.ref": "refs/tags/v1.0.0"}),
                    ("merge queue bot missing ref", {k: v for k, v in merge_queue_bot_push.items() if k != "github.ref"}),
                    ("merge queue bot wrong actor", merge_queue_bot_push | {"github.actor": "github-actions[bot]"}),
                    ("merge queue bot wrong actor_id", merge_queue_bot_push | {"github.actor_id": "118344675"}),
                    ("merge queue bot leading-zero actor_id", merge_queue_bot_push | {"github.actor_id": "0118344674"}),
                    ("merge queue bot empty actor_id", merge_queue_bot_push | {"github.actor_id": ""}),
                    ("merge queue bot missing actor_id", {k: v for k, v in merge_queue_bot_push.items() if k != "github.actor_id"}),
                    ("merge queue bot mismatched other human triggering_actor", merge_queue_bot_push | {"github.triggering_actor": "maintainer"}),
                    ("merge queue bot mismatched official app bot triggering_actor", merge_queue_bot_push | {"github.triggering_actor": "orbit-nckrtl[bot]"}),
                    ("merge queue bot mismatched other bot triggering_actor", merge_queue_bot_push | {"github.triggering_actor": "github-actions[bot]"}),
                    ("merge queue bot missing triggering_actor", {k: v for k, v in merge_queue_bot_push.items() if k != "github.triggering_actor"}),
                    ("owner rerun of merge queue bot push on alternate repo", merge_queue_bot_push | {
                        "github.repository": "other-org/orbit",
                        "github.triggering_actor": "nckrtl",
                    }),
                    ("owner rerun of merge queue bot push to feature branch", merge_queue_bot_push | {
                        "github.ref": "refs/heads/feature",
                        "github.triggering_actor": "nckrtl",
                    }),
                    ("owner rerun of merge_group event", merge_queue_bot_push | {
                        "github.event_name": "merge_group",
                        "github.triggering_actor": "nckrtl",
                    }),
                    ("owner rerun of merge queue bot wrong actor_id", merge_queue_bot_push | {
                        "github.actor_id": "118344675",
                        "github.triggering_actor": "nckrtl",
                    }),
                    ("owner rerun of merge queue bot wrong sender.id", merge_queue_bot_push | {
                        "github.event.sender.id": 118344675,
                        "github.triggering_actor": "nckrtl",
                    }),
                    ("owner rerun of other bot push to main", merge_queue_bot_push | {
                        "github.actor": "github-actions[bot]",
                        "github.event.sender.login": "github-actions[bot]",
                        "github.triggering_actor": "nckrtl",
                    }),
                    ("merge queue bot User sender.type", merge_queue_bot_push | {"github.event.sender.type": "User"}),
                    ("merge queue bot missing sender.type", {k: v for k, v in merge_queue_bot_push.items() if k != "github.event.sender.type"}),
                    ("merge queue bot wrong sender.login", merge_queue_bot_push | {"github.event.sender.login": "github-actions[bot]"}),
                    ("merge queue bot missing sender.login", {k: v for k, v in merge_queue_bot_push.items() if k != "github.event.sender.login"}),
                    ("merge queue bot wrong sender.id", merge_queue_bot_push | {"github.event.sender.id": 118344675}),
                    ("merge queue bot zero sender.id", merge_queue_bot_push | {"github.event.sender.id": 0}),
                    ("merge queue bot missing sender.id", {k: v for k, v in merge_queue_bot_push.items() if k != "github.event.sender.id"}),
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
                    ("official app bot flag false", official_app_bot_pr | {flag_key: "false"}),
                    ("official app bot flag empty", official_app_bot_pr | {flag_key: ""}),
                    ("official app bot flag 1", official_app_bot_pr | {flag_key: "1"}),
                    ("official app bot flag missing", {k: v for k, v in official_app_bot_pr.items() if k != flag_key}),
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
                    ("official app bot merge_group non-main queue ref", official_app_bot_pr | {
                        "github.event_name": "merge_group",
                        "github.ref": "refs/heads/gh-readonly-queue/other/pr-153",
                    }),
                    ("official app bot merge_group main ref", official_app_bot_pr | {
                        "github.event_name": "merge_group",
                        "github.ref": "refs/heads/main",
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
                    ("owner rerun of fork PR", owner_bot_pr_rerun | {
                        "github.event.pull_request.head.repo.full_name": "outsider/orbit",
                    }),
                    ("owner rerun on alternate repo", owner_bot_pr_rerun | {"github.repository": "other-org/orbit"}),
                    ("owner rerun of pull_request_target", owner_bot_pr_rerun | {"github.event_name": "pull_request_target"}),
                    ("owner rerun with flag off", owner_bot_pr_rerun | {flag_key: "false"}),
                    ("owner rerun with wrong author", owner_bot_pr_rerun | {"github.event.pull_request.user.id": 331678174}),
                    ("owner rerun with wrong actor", owner_bot_pr_rerun | {"github.actor": "dependabot[bot]"}),
                    ("owner rerun with wrong actor_id", owner_bot_pr_rerun | {"github.actor_id": "331678174"}),
                    ("owner rerun with wrong sender", owner_bot_pr_rerun | {"github.event.sender.id": 331678174}),
                    ("other human re-running official app bot PR", official_app_bot_pr | {
                        "github.triggering_actor": "maintainer",
                    }),
                    ("mismatched trigger: other bot re-running official app bot PR", official_app_bot_pr | {
                        "github.triggering_actor": "github-actions[bot]",
                    }),
                    ("mismatched trigger: missing triggering_actor on official app bot PR", {
                        k: v for k, v in official_app_bot_pr.items() if k != "github.triggering_actor"
                    }),
                    ("mismatched trigger: non-owner human acting on official app bot PR", official_app_bot_pr | {
                        "github.actor": "maintainer",
                        "github.actor_id": "42424242",
                        "github.triggering_actor": "maintainer",
                        "github.event.sender.type": "User",
                        "github.event.sender.login": "maintainer",
                        "github.event.sender.id": 42424242,
                    }),
                    ("mismatched trigger: official app bot acting on OWNER human PR", pr_base | {
                        "github.actor": "orbit-nckrtl[bot]",
                        "github.actor_id": "331678173",
                        "github.triggering_actor": "orbit-nckrtl[bot]",
                        "github.event.sender.type": "Bot",
                        "github.event.sender.login": "orbit-nckrtl[bot]",
                        "github.event.sender.id": 331678173,
                    }),
                    ("mismatched trigger: owner acting on official app bot fork PR", official_app_bot_pr | {
                        "github.event.pull_request.head.repo.full_name": "outsider/orbit",
                        "github.actor": "nckrtl",
                        "github.actor_id": "18613261",
                        "github.triggering_actor": "nckrtl",
                        "github.event.sender.type": "User",
                        "github.event.sender.login": "nckrtl",
                        "github.event.sender.id": 18613261,
                    }),
                    ("mismatched trigger: official app bot acting on verified human fork PR", verified_id_pr | {
                        "github.event.pull_request.head.repo.full_name": "outsider/orbit",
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
                    with self.subTest(label=label):
                        self.assertEqual(str(eval_github_expression(expr, ctx)), fallback_runner, label)

                # Boolean-only diagnostics agree with their guards on jobs that log full routing details.
                env_step = job["steps"][0]
                if not has_full_diag:
                    for env_key, env_expr in (env_step.get("env") or {}).items():
                        self.assertTrue(env_key.startswith("ROUTE_"), env_key)
                        for sample in (pr_base, verified_id_pr, official_app_bot_pr, push_base, merge_queue_bot_push, {}):
                            self.assertIsInstance(eval_github_expression(env_expr, sample), bool, (env_key, sample))
                    continue
                account_match_expr = env_step["env"]["ROUTE_PR_ACCOUNT_MATCH"]
                app_bot_match_expr = env_step["env"]["ROUTE_PR_APP_BOT_MATCH"]
                mq_bot_match_expr = env_step["env"]["ROUTE_PUSH_MERGE_QUEUE_BOT_MATCH"]
                self.assertIn("account_match=${ROUTE_PR_ACCOUNT_MATCH:-unset}", env_step["run"])
                self.assertIn("app_bot_match=${ROUTE_PR_APP_BOT_MATCH:-unset}", env_step["run"])
                self.assertIn("merge_queue_bot_push=${ROUTE_PUSH_MERGE_QUEUE_BOT_MATCH:-unset}", env_step["run"])
                for env_key, env_expr in env_step["env"].items():
                    self.assertTrue(env_key.startswith("ROUTE_"), env_key)
                    for sample in (pr_base, verified_id_pr, official_app_bot_pr, push_base, merge_queue_bot_push, {}):
                        self.assertIsInstance(eval_github_expression(env_expr, sample), bool, (env_key, sample))

                self.assertIs(eval_github_expression(account_match_expr, verified_id_pr), True)
                for label, ctx in (
                    ("non-exception PR", pr_base),
                    ("official app bot PR", official_app_bot_pr),
                    ("merge queue bot push", merge_queue_bot_push),
                    ("wrong PR author id", verified_id_pr | {"github.event.pull_request.user.id": 18613262}),
                    ("absent PR author id", {k: v for k, v in verified_id_pr.items() if k != "github.event.pull_request.user.id"}),
                    ("wrong actor_id", verified_id_pr | {"github.actor_id": "18613262"}),
                    ("absent actor_id", {k: v for k, v in verified_id_pr.items() if k != "github.actor_id"}),
                    ("different triggering_actor", verified_id_pr | {"github.triggering_actor": "other-human"}),
                    ("push event", push_base),
                    ("empty metadata", {}),
                ):
                    self.assertIs(eval_github_expression(account_match_expr, ctx), False, label)

                self.assertIs(eval_github_expression(app_bot_match_expr, official_app_bot_pr), True)
                self.assertIs(eval_github_expression(app_bot_match_expr, owner_bot_pr_rerun), True)
                for label, ctx in (
                    ("human OWNER PR", pr_base),
                    ("verified human PR", verified_id_pr),
                    ("merge queue bot push", merge_queue_bot_push),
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
                    ("other human rerun", official_app_bot_pr | {"github.triggering_actor": "maintainer"}),
                    ("wrong sender.type", official_app_bot_pr | {"github.event.sender.type": "User"}),
                    ("wrong sender.login", official_app_bot_pr | {"github.event.sender.login": "dependabot[bot]"}),
                    ("wrong sender.id", official_app_bot_pr | {"github.event.sender.id": 331678174}),
                    ("missing sender.id", {k: v for k, v in official_app_bot_pr.items() if k != "github.event.sender.id"}),
                    ("push event", push_base),
                    ("empty metadata", {}),
                ):
                    self.assertIs(eval_github_expression(app_bot_match_expr, ctx), False, label)

                self.assertIs(eval_github_expression(mq_bot_match_expr, merge_queue_bot_push), True)
                self.assertIs(eval_github_expression(mq_bot_match_expr, merge_queue_bot_push | {"github.triggering_actor": "nckrtl"}), True)
                self.assertIs(eval_github_expression(mq_bot_match_expr, merge_queue_bot_push | {"github.triggering_actor": "NCKRTL"}), True)
                for label, ctx in (
                    ("human push", push_base),
                    ("human PR", pr_base),
                    ("official app bot PR", official_app_bot_pr),
                    ("merge_group event", merge_queue_bot_push | {"github.event_name": "merge_group"}),
                    ("non-main push", merge_queue_bot_push | {"github.ref": "refs/heads/feature"}),
                    ("wrong actor", merge_queue_bot_push | {"github.actor": "github-actions[bot]"}),
                    ("wrong actor_id", merge_queue_bot_push | {"github.actor_id": "118344675"}),
                    ("leading-zero actor_id", merge_queue_bot_push | {"github.actor_id": "0118344674"}),
                    ("mismatched other human triggering_actor", merge_queue_bot_push | {"github.triggering_actor": "maintainer"}),
                    ("mismatched other bot triggering_actor", merge_queue_bot_push | {"github.triggering_actor": "github-actions[bot]"}),
                    ("wrong sender.type", merge_queue_bot_push | {"github.event.sender.type": "User"}),
                    ("wrong sender.login", merge_queue_bot_push | {"github.event.sender.login": "github-actions[bot]"}),
                    ("wrong sender.id", merge_queue_bot_push | {"github.event.sender.id": 118344675}),
                    ("missing sender.id", {k: v for k, v in merge_queue_bot_push.items() if k != "github.event.sender.id"}),
                    ("empty metadata", {}),
                ):
                    self.assertIs(eval_github_expression(mq_bot_match_expr, ctx), False, label)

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

        # macos-agent and macos-ipc route to fast physical Macs (orbit-studio).
        self.assertEqual(job["runs-on"], ORBIT_STUDIO_RUNS_ON)
        self.assertEqual(load("macos-ipc.yml")["jobs"]["swift"]["runs-on"], ORBIT_STUDIO_RUNS_ON)

        # Repo-pinned Rust 1.100.1 verified against rust-toolchain.toml.
        pin = re.search(r'channel = "([^"]+)"', (ROOT / "rust-toolchain.toml").read_text())[1]
        self.assertEqual(pin, "1.100.1")
        rust_step = by_name["Verify pinned Rust toolchain"]
        self.assertIn("rust-toolchain.toml", rust_step["run"])
        self.assertIn("rustup show active-toolchain", rust_step["run"])
        self.assertIn('rustc ${expected} ', rust_step["run"])

        # Locked check and both macOS unit-test steps enforce nonzero passing tests.
        self.assertTrue(any(s.get("run") == "cargo check --locked --package orbit-agent" for s in steps))
        install_step = by_name["macOS agent installer unit tests"]
        self.assertIn("cargo test --locked --package orbit-agent-tools agent_install::", install_step["run"])
        self.assertIn("(( passed > 0 ))", install_step["run"])
        self.assertIsNotNone(re.search(r"passed=\"\$\((awk .*?)\)\"", install_step["run"]))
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

    def test_macos_agent_repeats_the_bus_tests_and_stops_at_any_run_that_is_not_whole(self):
        steps = [s for s in self.jobs["macos-agent"]["steps"] if s.get("name") == "macOS bus tests, run after run"]
        self.assertEqual(len(steps), 1)
        step = steps[0]
        self.assertNotIn("if", step)
        self.assertNotIn("continue-on-error", step)
        state = "state_goes_over_the_bus_on_each_connection_above_all_before"
        orphans = "the_startup_pass_asks_the_hub_for_the_instances_over_the_bus"
        for name in (state, orphans):
            self.assertIn(f"fn {name}()", (ROOT / "crates/agent/src/macos/bus_tests.rs").read_text())
        # Cargo as the step sees it: `listed` tests, one of them ignored, and what run `bad` prints and exits with.
        fake = """#!/usr/bin/env bash
echo "$*" >> "$CALLS"
case " $* " in
  *" --list --ignored "*) echo "macos::bus_tests::live: test"; exit 0 ;;
  *" --list "*) for name in $LISTED live; do echo "macos::bus_tests::$name: test"; done; exit 0 ;;
esac
run="$(grep -vc -- --list "$CALLS")"
status=0
for name in $LISTED; do
  if [[ "$run" == "$BAD_RUN" && "$name" == "$BAD_TEST" ]]; then
    [[ "$BAD" == silent ]] || { echo "test macos::bus_tests::$name ... FAILED"; status=101; }
  else
    echo "test macos::bus_tests::$name ... ok"
  fi
done
echo "test macos::bus_tests::live ... ignored, requires a server"
exit "$status"
"""
        whole = f"another {state} {orphans}"
        for label, listed, bad_run, bad, runs, passes in (
            ("every run is whole", whole, 0, "", 20, True),
            ("the last run fails", whole, 20, "failed", 20, False),
            ("an earlier run fails", whole, 3, "failed", 3, False),
            ("a run leaves a test out", whole, 7, "silent", 7, False),
            ("an affected test is gone", f"another {state}", 0, "", 0, False),
            ("nothing matches", "", 0, "", 0, False),
        ):
            with self.subTest(label), tempfile.TemporaryDirectory() as tmp:
                cargo, calls = Path(tmp) / "cargo", Path(tmp) / "calls"
                cargo.write_text(fake)
                cargo.chmod(0o755)
                calls.write_text("")
                env = {"PATH": f"{tmp}:/usr/bin:/bin", "RUNNER_TEMP": tmp, "CALLS": str(calls), "LISTED": listed,
                       "BAD_RUN": str(bad_run), "BAD_TEST": orphans, "BAD": bad}
                proc = subprocess.run(["bash", "-c", step["run"]], env=env, capture_output=True, text=True)
                self.assertEqual(proc.returncode == 0, passes, proc.stdout + proc.stderr)
                self.assertEqual("::error::" in proc.stdout, not passes, proc.stdout)
                ran = [call for call in calls.read_text().splitlines() if "--list" not in call]
                self.assertEqual(len(ran), runs)
                for call in ran:
                    self.assertTrue(call.startswith(
                        "test --locked --package orbit-agent --bin orbit-agent macos::bus_tests:: -- "), call)
                    # Every test at once, whatever the runner's number of cores.
                    self.assertIn("--test-threads=3", call.split())
                self.assertEqual(sorted(path.name for path in Path(tmp).iterdir()), ["calls", "cargo"])

    def test_macos_agent_self_hosted_short_private_work_root(self):
        steps = {s.get("name"): s for s in self.jobs["macos-agent"]["steps"] if s.get("name")}
        iso, cleanup = steps["Isolate self-hosted work and temp directories"], steps["Clean up self-hosted work and temp directories"]
        self.assertTrue(cleanup["if"].startswith("always() && "))
        fixtures = []
        try:
            with tempfile.TemporaryDirectory() as sandbox:
                long_runner_temp = Path(sandbox) / "Users/runner/actions-runner/_work/_temp" / ("r" * 40)
                long_runner_temp.mkdir(parents=True)
                gh_env = Path(sandbox) / "github_env"
                gh_env.write_text("")
                sibling = Path(subprocess.check_output(["mktemp", "-d", "/tmp/on.XXXXXXXX"], text=True).strip())
                fixtures.append(sibling)

                setup = subprocess.run(["bash", "-c", iso["run"]], capture_output=True, text=True,
                                       env={"PATH": "/usr/bin:/bin", "RUNNER_TEMP": str(long_runner_temp), "GITHUB_ENV": str(gh_env)})
                self.assertEqual(setup.returncode, 0, (setup.stdout, setup.stderr))
                exported = dict(line.split("=", 1) for line in gh_env.read_text().splitlines() if "=" in line)
                work_dir = Path(exported["ORBIT_RUNNER_WORK_DIR"])
                fixtures.append(work_dir)

                self.assertNotIn("CARGO_BUILD_JOBS", exported)
                self.assertEqual(exported["CARGO_TARGET_DIR"], str(work_dir / "target"))
                self.assertEqual(exported["TMPDIR"], str(work_dir / "tmp"))
                self.assertRegex(str(work_dir), r"^/tmp/on\.[A-Za-z0-9]{8}$")
                self.assertFalse(work_dir.is_symlink())
                for d in (work_dir, work_dir / "target", work_dir / "tmp"):
                    self.assertEqual(stat.S_IMODE(os.lstat(d).st_mode), 0o700, d)
                self.assertGreater(len(f"{long_runner_temp}/tmp/.tmpXXXXXX/missing.sock".encode()), 103)
                self.assertLessEqual(len(f"/private{exported['TMPDIR']}/.tmpXXXXXX/missing.sock".encode()), 103)

                (work_dir / "target/artifact").write_text("x")
                (work_dir / "tmp/artifact").write_text("x")
                for val in (str(work_dir), str(work_dir), ""):
                    res = subprocess.run(["bash", "-c", cleanup["run"]], capture_output=True, text=True,
                                         env={"PATH": "/usr/bin:/bin", "ORBIT_RUNNER_WORK_DIR": val})
                    self.assertEqual(res.returncode, 0, (val, res.stdout, res.stderr))
                self.assertFalse(work_dir.exists())
                self.assertTrue(sibling.is_dir())

                symlink = Path(subprocess.check_output(["mktemp", "-d", "/tmp/on.XXXXXXXX"], text=True).strip())
                symlink.rmdir()
                symlink.symlink_to(sibling)
                fixtures.append(symlink)
                for bad in ("/tmp", "/tmp/on.1234567", f"/tmp/on.12345678/../{sibling.name}", str(symlink)):
                    res = subprocess.run(["bash", "-c", cleanup["run"]], capture_output=True, text=True,
                                         env={"PATH": "/usr/bin:/bin", "ORBIT_RUNNER_WORK_DIR": bad})
                    self.assertNotEqual(res.returncode, 0, (bad, res.stdout, res.stderr))
                    self.assertTrue(sibling.is_dir(), bad)
        finally:
            for p in fixtures:
                p.unlink(missing_ok=True) if (p.is_symlink() or p.is_file()) else shutil.rmtree(p, ignore_errors=True)

    def test_release_jobs_self_hosted_warm_target_policy_and_temp_isolation(self):
        """Self-hosted main-only release jobs isolate only per-run TMPDIR/work root (no dead per-run
        CARGO_TARGET_DIR), use a per-runner persistent release target directory capped at 4 GiB, and
        wipe it on a clean plan."""
        specs = (
            ("release-binaries", "or", lambda home, slot: home / ".cache/orbit-release-target/linux" / slot),
            ("release-agent-darwin", "on", lambda home, slot: home / ".cache/orbit-ci-release-agent" / slot),
        )
        fixtures = []
        try:
            for job_name, prefix, target_for in specs:
                with self.subTest(job=job_name):
                    job_steps = self.jobs[job_name]["steps"]
                    by_name = {s.get("name"): s for s in job_steps if s.get("name")}
                    iso = by_name["Isolate self-hosted work and temp directories"]
                    warm = by_name["Reuse warm self-hosted release target"]
                    cleanup = by_name["Clean up self-hosted work and temp directories"]

                    # Isolation and warm target share the exact self-hosted predicate and stay adjacent.
                    self.assertEqual(iso["if"], "runner.environment != 'github-hosted'")
                    self.assertEqual(warm["if"], "runner.environment != 'github-hosted'")
                    self.assertEqual(warm["env"]["CLEAN_BUILD"], "${{ needs.admission.outputs.clean }}")
                    self.assertEqual(cleanup["if"], "always() && runner.environment != 'github-hosted' && env.ORBIT_RUNNER_WORK_DIR != ''")
                    self.assertEqual(job_steps.index(warm), job_steps.index(iso) + 1)

                    # No dead per-run CARGO_TARGET_DIR setup in the release job's isolation step.
                    self.assertNotIn("CARGO_TARGET_DIR", iso["run"])
                    self.assertNotIn("/target", iso["run"])

                    with tempfile.TemporaryDirectory() as sandbox:
                        root = Path(sandbox)
                        fake_repo = root / "repo"
                        (fake_repo / "assets").mkdir(parents=True)
                        (fake_repo / "assets/out.bin").write_text("bin")
                        gh_env = root / "github_env"
                        gh_env.write_text("")
                        sibling = Path(subprocess.check_output(["mktemp", "-d", f"/tmp/{prefix}.XXXXXXXX"], text=True).strip())
                        fixtures.append(sibling)

                        # Isolation exports only TMPDIR and ORBIT_RUNNER_WORK_DIR (never CARGO_TARGET_DIR).
                        res = subprocess.run(
                            ["bash", "-c", iso["run"]],
                            cwd=fake_repo,
                            capture_output=True,
                            text=True,
                            env={"PATH": "/usr/bin:/bin", "GITHUB_ENV": str(gh_env)},
                        )
                        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
                        exported = dict(line.split("=", 1) for line in gh_env.read_text().splitlines() if "=" in line)
                        work_dir = Path(exported["ORBIT_RUNNER_WORK_DIR"])
                        fixtures.append(work_dir)
                        self.assertNotIn("CARGO_TARGET_DIR", exported)
                        self.assertNotIn("CARGO_BUILD_JOBS", exported)
                        self.assertFalse((work_dir / "target").exists())
                        self.assertEqual(exported["TMPDIR"], str(work_dir / "tmp"))
                        self.assertRegex(str(work_dir), rf"^/tmp/{prefix}\.[A-Za-z0-9]{{8}}$")
                        for d in (work_dir, work_dir / "tmp"):
                            self.assertEqual(stat.S_IMODE(os.lstat(d).st_mode), 0o700, d)

                        # Cleanup removes work_dir and assets/, preserves siblings, and refuses unsafe paths.
                        (work_dir / "tmp/scratch").write_text("x")
                        for val in (str(work_dir), str(work_dir), ""):
                            c_res = subprocess.run(
                                ["bash", "-c", cleanup["run"]],
                                cwd=fake_repo,
                                capture_output=True,
                                text=True,
                                env={"PATH": "/usr/bin:/bin", "ORBIT_RUNNER_WORK_DIR": val},
                            )
                            self.assertEqual(c_res.returncode, 0, (val, c_res.stdout, c_res.stderr))
                        self.assertFalse(work_dir.exists())
                        self.assertFalse((fake_repo / "assets").exists())
                        self.assertTrue(sibling.is_dir())

                        symlink = Path(subprocess.check_output(["mktemp", "-d", f"/tmp/{prefix}.XXXXXXXX"], text=True).strip())
                        symlink.rmdir()
                        symlink.symlink_to(sibling)
                        fixtures.append(symlink)
                        for bad in ("/tmp", f"/tmp/{prefix}.1234567", f"/tmp/{prefix}.12345678/../{sibling.name}", str(symlink)):
                            c_res = subprocess.run(
                                ["bash", "-c", cleanup["run"]],
                                cwd=fake_repo,
                                capture_output=True,
                                text=True,
                                env={"PATH": "/usr/bin:/bin", "ORBIT_RUNNER_WORK_DIR": bad},
                            )
                            self.assertNotEqual(c_res.returncode, 0, (bad, c_res.stdout, c_res.stderr))
                            self.assertTrue(sibling.is_dir(), bad)

                        # Per-runner warm release cache folders, clean-plan wipe, and 4 GiB prune cap.
                        import hashlib

                        fake_home = root / "home"
                        fake_home.mkdir()
                        stub_bin = root / "bin"
                        stub_bin.mkdir()
                        du_stub = stub_bin / "du"
                        du_stub.write_text('#!/usr/bin/env bash\nprintf "%s\\t%s\\n" "${FAKE_DU_KB:-100}" "$2"\n')
                        du_stub.chmod(0o755)

                        def expected_slot(runner_name, runner_workspace):
                            digest = hashlib.sha256(f"{runner_name}\0{runner_workspace}".encode()).hexdigest()
                            prefix = re.sub(r"[^A-Za-z0-9._-]", "", runner_name or "local")[:24]
                            if not re.match(r"^[A-Za-z0-9]", prefix):
                                prefix = "local"
                            return f"{prefix}-{digest}"

                        def run_warm(*, runner_name, runner_workspace="/work/slot-1/orbit", clean="false", du_kb="100"):
                            env_file = root / "warm_env"
                            env_file.write_text("")
                            proc = subprocess.run(
                                ["bash", "-c", warm["run"]],
                                cwd=fake_repo,
                                capture_output=True,
                                text=True,
                                env={
                                    "PATH": f"{stub_bin}:/usr/bin:/bin",
                                    "HOME": str(fake_home),
                                    "GITHUB_ENV": str(env_file),
                                    "RUNNER_NAME": runner_name,
                                    "RUNNER_WORKSPACE": runner_workspace,
                                    "CLEAN_BUILD": clean,
                                    "FAKE_DU_KB": du_kb,
                                },
                            )
                            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                            vals = dict(line.split("=", 1) for line in env_file.read_text().splitlines() if "=" in line)
                            return proc, vals

                        # Distinct runners get separate, deterministic 0700 per-runner directories.
                        _, env_a = run_warm(runner_name="runner-a", runner_workspace="/work/slot-1/orbit")
                        _, env_b = run_warm(runner_name="runner-b", runner_workspace="/work/slot-1/orbit")
                        dir_a = target_for(fake_home, expected_slot("runner-a", "/work/slot-1/orbit"))
                        dir_b = target_for(fake_home, expected_slot("runner-b", "/work/slot-1/orbit"))
                        self.assertEqual(env_a["CARGO_TARGET_DIR"], str(dir_a))
                        self.assertEqual(env_b["CARGO_TARGET_DIR"], str(dir_b))
                        self.assertNotEqual(dir_a, dir_b)
                        for d in (dir_a, dir_b, dir_a.parent):
                            self.assertEqual(stat.S_IMODE(os.lstat(d).st_mode), 0o700, d)

                        # Colliding sanitized names ("runner 12" vs "runner12", "runner/1 2") and same
                        # runner name on different runner workspaces get distinct, non-colliding slots.
                        collision_cases = (
                            ("runner 12", "/work/slot-1/orbit"),
                            ("runner12", "/work/slot-1/orbit"),
                            ("runner/1 2", "/work/slot-1/orbit"),
                            ("runner-a", "/work/slot-2/orbit"),
                            ("", "/work/slot-1/orbit"),
                            (".", "/work/slot-1/orbit"),
                            ("..", "/work/slot-1/orbit"),
                            ("-dash", "/work/slot-1/orbit"),
                        )
                        seen_dirs = {dir_a, dir_b}
                        by_case = {}
                        for raw_name, raw_ws in collision_cases:
                            _, vals = run_warm(runner_name=raw_name, runner_workspace=raw_ws)
                            slot_dir = Path(vals["CARGO_TARGET_DIR"])
                            self.assertEqual(slot_dir, target_for(fake_home, expected_slot(raw_name, raw_ws)), (raw_name, raw_ws))
                            self.assertNotIn(slot_dir, seen_dirs, (raw_name, raw_ws))
                            seen_dirs.add(slot_dir)
                            by_case[(raw_name, raw_ws)] = slot_dir
                            self.assertEqual(stat.S_IMODE(os.lstat(slot_dir).st_mode), 0o700, slot_dir)

                        # Cleaning or pruning "runner 12" never touches "runner12", and cleaning/pruning
                        # "runner-a" on slot-1 never touches "runner-a" on slot-2.
                        dir_space = by_case[("runner 12", "/work/slot-1/orbit")]
                        dir_compact = by_case[("runner12", "/work/slot-1/orbit")]
                        dir_a_ws2 = by_case[("runner-a", "/work/slot-2/orbit")]
                        sentinel_space = dir_space / "sentinel"
                        sentinel_compact = dir_compact / "sentinel"
                        sentinel_a_ws2 = dir_a_ws2 / "sentinel"
                        sentinel_space.write_text("space")
                        sentinel_compact.write_text("compact")
                        sentinel_a_ws2.write_text("ws2")

                        run_warm(runner_name="runner 12", runner_workspace="/work/slot-1/orbit", clean="true", du_kb="100")
                        self.assertFalse(sentinel_space.exists())
                        self.assertTrue(sentinel_compact.is_file())

                        sentinel_space.write_text("space-2")
                        proc, _ = run_warm(runner_name="runner 12", runner_workspace="/work/slot-1/orbit", clean="false", du_kb="4194305")
                        self.assertIn("Pruning oversized self-hosted release target", proc.stdout)
                        self.assertFalse(sentinel_space.exists())
                        self.assertTrue(sentinel_compact.is_file())

                        # Warm reuse keeps existing target contents up to and including exactly 4 GiB (4194304 KiB).
                        sentinel_a = dir_a / "sentinel"
                        sentinel_b = dir_b / "sentinel"
                        sentinel_a.write_text("warm-a")
                        sentinel_b.write_text("warm-b")
                        proc, _ = run_warm(runner_name="runner-a", runner_workspace="/work/slot-1/orbit", clean="false", du_kb="4194304")
                        self.assertTrue(sentinel_a.is_file())
                        self.assertNotIn("Pruning oversized self-hosted release target", proc.stdout)

                        # Exceeding 4 GiB (4194305 KiB) prunes and recreates only that runner+workspace folder.
                        proc, env_pruned = run_warm(runner_name="runner-a", runner_workspace="/work/slot-1/orbit", clean="false", du_kb="4194305")
                        self.assertIn("Pruning oversized self-hosted release target", proc.stdout)
                        self.assertEqual(env_pruned["CARGO_TARGET_DIR"], str(dir_a))
                        self.assertFalse(sentinel_a.exists())
                        self.assertTrue(sentinel_b.is_file())
                        self.assertTrue(sentinel_a_ws2.is_file())
                        self.assertEqual(stat.S_IMODE(os.lstat(dir_a).st_mode), 0o700)

                        # A clean plan wipes and recreates only that runner+workspace folder even when under 4 GiB.
                        sentinel_a.write_text("warm-a-2")
                        _, env_clean = run_warm(runner_name="runner-a", runner_workspace="/work/slot-1/orbit", clean="true", du_kb="100")
                        self.assertEqual(env_clean["CARGO_TARGET_DIR"], str(dir_a))
                        self.assertFalse(sentinel_a.exists())
                        self.assertTrue(sentinel_b.is_file())
                        self.assertTrue(sentinel_a_ws2.is_file())
                        self.assertEqual(stat.S_IMODE(os.lstat(dir_a).st_mode), 0o700)
        finally:
            for p in fixtures:
                p.unlink(missing_ok=True) if (p.is_symlink() or p.is_file()) else shutil.rmtree(p, ignore_errors=True)

    def test_gpui_macos_provisions_node_before_web_panel_tests_on_all_runners(self):
        steps = load("conn-gpui-checks.yml")["jobs"]["macos"]["steps"]
        checks = next(i for i, step in enumerate(steps) if step.get("name") == "Run GPUI checks")
        self.assertTrue(any(
            step.get("uses", "").startswith("actions/setup-node@")
            and step.get("with", {}).get("node-version")
            and "if" not in step
            for step in steps[:checks]
        ), "GPUI web panel tests require Node on both hosted and self-hosted macOS")

    def test_conn_mac_and_ios_mini_vm_invariants_isolation_toolchain_and_caches(self):
        gpui_doc = load("conn-gpui-checks.yml")
        ios_doc = load("conn-ios-checks.yml")
        self.assertEqual(gpui_doc["permissions"], {"contents": "read"})
        self.assertEqual(ios_doc["permissions"], {"contents": "read"})
        gpui = gpui_doc["jobs"]["macos"]
        ios = ios_doc["jobs"]["apple"]
        self.assertNotIn("permissions", gpui)
        self.assertNotIn("permissions", ios)
        self.assertEqual(gpui["env"]["CARGO_PROFILE_DEV_DEBUG_ASSERTIONS"], "true")
        self.assertEqual(gpui["env"]["CONN_REQUIRE_CEF_STRESS"], "1")

        gpui_steps = {s.get("name"): s for s in gpui["steps"] if s.get("name")}
        ios_steps = {s.get("name"): s for s in ios["steps"] if s.get("name")}

        # Checkout persists no credentials and cleans the workspace on both.
        for label, job in (("gpui", gpui), ("ios", ios)):
            checkout = next(s for s in job["steps"] if s.get("uses", "").startswith("actions/checkout@"))
            self.assertIs(checkout["with"]["persist-credentials"], False, label)
            self.assertIs(checkout["with"]["clean"], True, label)

        # Setup Rust (dtolnay/rust-toolchain) is hosted-only so Mini VM default Rust 1.100.1 stays intact.
        self.assertEqual(gpui_steps["Setup Rust"]["if"], "runner.environment == 'github-hosted'")
        self.assertEqual(ios_steps["Setup Rust"]["if"], "runner.environment == 'github-hosted'")

        # Hosted caches are never restored or saved on Mini VM; hosted cold/main behavior is preserved.
        for step_name, expect_cold in (
            ("Restore CEF", False),
            ("Restore Cargo", True),
            ("Save CEF", False),
            ("Save Cargo on main", True),
        ):
            cond = gpui_steps[step_name]["if"]
            self.assertIn("runner.environment == 'github-hosted'", cond, step_name)
            for runner_env in ("self-hosted", ""):
                self.assertFalse(
                    bool(eval_github_expression(cond, {
                        "runner.environment": runner_env,
                        "inputs.cold": False,
                        "github.event_name": "push",
                        "github.ref": "refs/heads/main",
                        "steps.cef-cache.outputs.cache-hit": "false",
                        "steps.cargo-cache.outputs.cache-hit": "false",
                    })),
                    (step_name, runner_env),
                )
            self.assertTrue(
                bool(eval_github_expression(cond, {
                    "runner.environment": "github-hosted",
                    "inputs.cold": False,
                    "github.event_name": "push",
                    "github.ref": "refs/heads/main",
                    "steps.cef-cache.outputs.cache-hit": "false",
                    "steps.cargo-cache.outputs.cache-hit": "false",
                })),
                (step_name, "github-hosted"),
            )
            if expect_cold:
                self.assertFalse(
                    bool(eval_github_expression(cond, {
                        "runner.environment": "github-hosted",
                        "inputs.cold": True,
                        "github.event_name": "push",
                        "github.ref": "refs/heads/main",
                        "steps.cargo-cache.outputs.cache-hit": "false",
                    })),
                    (step_name, "cold"),
                )

        for step_name in ("Restore Cargo", "Save Cargo on main"):
            cond = ios_steps[step_name]["if"]
            self.assertIn("runner.environment == 'github-hosted'", cond, step_name)
            for runner_env in ("self-hosted", ""):
                self.assertFalse(
                    bool(eval_github_expression(cond, {
                        "runner.environment": runner_env,
                        "inputs.cold": False,
                        "github.event_name": "push",
                        "github.ref": "refs/heads/main",
                        "steps.cargo-cache.outputs.cache-hit": "false",
                    })),
                    ("ios", step_name, runner_env),
                )
            self.assertTrue(
                bool(eval_github_expression(cond, {
                    "runner.environment": "github-hosted",
                    "inputs.cold": False,
                    "github.event_name": "push",
                    "github.ref": "refs/heads/main",
                    "steps.cargo-cache.outputs.cache-hit": "false",
                })),
                ("ios", step_name, "github-hosted"),
            )
            self.assertFalse(
                bool(eval_github_expression(cond, {
                    "runner.environment": "github-hosted",
                    "inputs.cold": True,
                    "github.event_name": "push",
                    "github.ref": "refs/heads/main",
                    "steps.cargo-cache.outputs.cache-hit": "false",
                })),
                ("ios", step_name, "cold"),
            )
        # apple always builds ConnCore.xcframework so full xcodebuild build and ConnTests can link.
        self.assertNotIn("if", ios_steps["Build conn-ffi for iOS and package ConnCore.xcframework"])

        # GPUI CEF path uses runner.temp on hosted and private Mini VM dir on self-hosted.
        for step_name in (
            "Provision pinned CEF runtime",
            "Run GPUI checks",
            "Run early_malloc_zone and sqlite_across_cef integration tests",
        ):
            cef_expr = gpui_steps[step_name]["env"]["CONN_GPUI_CEF_DIR"]
            self.assertEqual(
                str(eval_github_expression(cef_expr, {
                    "runner.environment": "github-hosted",
                    "runner.temp": "/Users/runner/work/_temp",
                    "env.CONN_GPUI_CEF_DIR": "",
                })),
                "/Users/runner/work/_temp/conn-gpui-cef",
                step_name,
            )
            self.assertEqual(
                str(eval_github_expression(cef_expr, {
                    "runner.environment": "self-hosted",
                    "runner.temp": "/Users/runner/work/_temp",
                    "env.CONN_GPUI_CEF_DIR": "/tmp/om.12345678/cef",
                })),
                "/tmp/om.12345678/cef",
                step_name,
            )

        # Real tests, stress and SDK gates are preserved.
        self.assertIn("clang -fsyntax-only -Wall -Wextra -Werror conn/apps/gpui/crates/conn-web/native/early_malloc_zone.c",
                      gpui_steps["Syntax-check early_malloc_zone.c"]["run"])
        self.assertIn("cargo run --locked -p conn-web --features cef --example ensure_cef",
                      gpui_steps["Provision pinned CEF runtime"]["run"])
        self.assertEqual(gpui_steps["Run GPUI checks"]["run"], "conn/apps/gpui/scripts/check.sh --gpui-only")
        self.assertEqual(
            gpui_steps["Run early_malloc_zone and sqlite_across_cef integration tests"]["run"],
            "cargo test --locked -p conn-web --features cef --test early_malloc_zone --test sqlite_across_cef",
        )
        self.assertIn("xcodebuild -version", ios_steps["The iOS SDK covers the deployment target"]["run"])
        self.assertIn("xcrun --sdk iphonesimulator --show-sdk-version", ios_steps["The iOS SDK covers the deployment target"]["run"])
        self.assertEqual(ios_steps["Build conn-ffi for iOS and package ConnCore.xcframework"]["run"], "scripts/build-core.sh")
        self.assertIn("xcodebuild", ios_steps["Build Conn app unsigned (generic iOS)"]["run"])
        self.assertIn("CODE_SIGNING_ALLOWED=NO", ios_steps["Build Conn app unsigned (generic iOS)"]["run"])
        self.assertIn("bootstatus", ios_steps["Create and boot disposable iOS simulator"]["run"])
        self.assertIn("-only-testing:ConnTests", ios_steps["Run ConnTests on headless iOS simulator"]["run"])
        self.assertEqual(
            ios_steps["Shut down and delete disposable iOS simulator"]["if"],
            "always() && env.SIMULATOR_UDID != ''",
        )

        # Offline validation of macOS 27 + SDK 27 check for GPUI and iOS.
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = Path(tmp) / "bin"
            bin_dir.mkdir()

            def write_stub(name, body):
                p = bin_dir / name
                p.write_text(f"#!/usr/bin/env bash\n{body}\n")
                p.chmod(p.stat().st_mode | stat.S_IXUSR)

            for wf_label, step in (("gpui", gpui["steps"][0]), ("ios", ios["steps"][0])):
                for case, os_ver, sdk_ver, expect_rc in (
                    ("macOS 27 + SDK 27", "27.0", "27.0", 0),
                    ("macOS 26", "26.4", "27.0", 1),
                    ("SDK 26", "27.0", "26.4", 1),
                ):
                    write_stub("sw_vers", f'if [[ "$1" == "-productVersion" ]]; then echo "{os_ver}"; else echo "27A1"; fi')
                    write_stub("xcrun", f'echo "{sdk_ver}"')
                    write_stub("xcode-select", 'echo "/Applications/Xcode.app/Contents/Developer"')
                    write_stub("xcodebuild", 'echo "Xcode 27.0"')
                    proc = subprocess.run(["bash", "-c", step["run"]], env={"PATH": f"{bin_dir}:/usr/bin:/bin"},
                                          capture_output=True, text=True)
                    self.assertEqual(proc.returncode, expect_rc, (wf_label, case, proc.stdout, proc.stderr))

        # Offline validation of unprivileged Rust 1.99.1 install/verify without altering default 1.100.1.
        for wf_label, step, work_dir, need_targets in (
            ("gpui", gpui_steps["Verify pinned Rust toolchain"], ROOT / "conn/apps/gpui", False),
            ("ios", ios_steps["Verify pinned Rust toolchain"], ROOT / "conn", True),
        ):
            for mode in ("missing_toolchain", "missing_extras", "already_installed", "github_hosted"):
                with self.subTest(toolchain_check=wf_label, mode=mode), tempfile.TemporaryDirectory() as tmp:
                    fake_home = Path(tmp) / "home"
                    cargo_bin = fake_home / ".cargo/bin"
                    cargo_bin.mkdir(parents=True)
                    state_dir = Path(tmp) / "state"
                    state_dir.mkdir()
                    log_file = Path(tmp) / "rustup.log"
                    gh_path = Path(tmp) / "github_path"
                    gh_path.write_text("")
                    if mode in ("already_installed", "github_hosted"):
                        (state_dir / "components").write_text(
                            "rustc-aarch64-apple-darwin\nrustfmt-aarch64-apple-darwin\nclippy-aarch64-apple-darwin\n"
                        )
                        (state_dir / "targets").write_text(
                            "aarch64-apple-darwin\naarch64-apple-ios\naarch64-apple-ios-sim\n"
                        )
                    elif mode == "missing_extras":
                        (state_dir / "components").write_text("rustc-aarch64-apple-darwin\nrustfmt-aarch64-apple-darwin\n")
                        (state_dir / "targets").write_text("aarch64-apple-darwin\naarch64-apple-ios\n")

                    rustup_script = cargo_bin / "rustup"
                    rustup_script.write_text(
                        "#!/usr/bin/env bash\n"
                        "set -euo pipefail\n"
                        f'STATE="{state_dir}"\n'
                        f'LOG="{log_file}"\n'
                        'printf "%s\\n" "$*" >> "$LOG"\n'
                        'case "$1" in\n'
                        '  default) echo "must never change default" >&2; exit 99 ;;\n'
                        '  toolchain)\n'
                        '    if [[ "$*" == *"--default"* ]]; then echo "must never pass --default" >&2; exit 99; fi\n'
                        '    printf "rustc-aarch64-apple-darwin\\nrustfmt-aarch64-apple-darwin\\nclippy-aarch64-apple-darwin\\n" > "$STATE/components"\n'
                        '    printf "aarch64-apple-darwin\\n" > "$STATE/targets"\n'
                        '    if [[ "$*" == *"aarch64-apple-ios"* ]]; then\n'
                        '      printf "aarch64-apple-ios\\naarch64-apple-ios-sim\\n" >> "$STATE/targets"\n'
                        '    fi\n'
                        '    ;;\n'
                        '  component)\n'
                        '    if [[ "$2" == "list" ]]; then\n'
                        '      [[ -f "$STATE/components" ]] || exit 1\n'
                        '      cat "$STATE/components"\n'
                        '    elif [[ "$2" == "add" ]]; then\n'
                        '      printf "%s-aarch64-apple-darwin\\n" "${@: -1}" >> "$STATE/components"\n'
                        '    fi\n'
                        '    ;;\n'
                        '  target)\n'
                        '    if [[ "$2" == "list" ]]; then\n'
                        '      [[ -f "$STATE/targets" ]] || exit 1\n'
                        '      cat "$STATE/targets"\n'
                        '    elif [[ "$2" == "add" ]]; then\n'
                        '      printf "%s\\n" "${@: -1}" >> "$STATE/targets"\n'
                        '    fi\n'
                        '    ;;\n'
                        '  show)\n'
                        '    echo "1.99.1-aarch64-apple-darwin (overridden by rust-toolchain.toml)"\n'
                        '    ;;\n'
                        'esac\n'
                    )
                    rustup_script.chmod(0o755)
                    for tool, out in (("rustc", "rustc 1.99.1 (stub)"), ("cargo", "cargo 1.99.1 (stub)")):
                        p = cargo_bin / tool
                        p.write_text(f"#!/usr/bin/env bash\necho '{out}'\n")
                        p.chmod(0o755)

                    env = {
                        "PATH": "/usr/bin:/bin",
                        "HOME": str(fake_home),
                        "GITHUB_PATH": str(gh_path),
                        "RUST_TOOLCHAIN": "1.99.1",
                        "RUNNER_ENV": "github-hosted" if mode == "github_hosted" else "self-hosted",
                    }
                    proc = subprocess.run(["bash", "-c", step["run"]], cwd=work_dir, env=env, capture_output=True, text=True)
                    self.assertEqual(proc.returncode, 0, (wf_label, mode, proc.stdout, proc.stderr))
                    logged = log_file.read_text() if log_file.exists() else ""
                    self.assertNotIn("default", logged)
                    if mode == "missing_toolchain":
                        self.assertIn("toolchain install 1.99.1 --profile minimal --component rustfmt,clippy", logged)
                        self.assertIn("--no-self-update", logged)
                        if need_targets:
                            self.assertIn("--target aarch64-apple-ios,aarch64-apple-ios-sim", logged)
                    elif mode == "missing_extras":
                        self.assertNotIn("toolchain install", logged)
                        self.assertIn("component add --toolchain 1.99.1 clippy", logged)
                        if need_targets:
                            self.assertIn("target add --toolchain 1.99.1 aarch64-apple-ios-sim", logged)
                    else:
                        self.assertNotIn("toolchain install", logged)
                        self.assertNotIn("component add", logged)
                        self.assertNotIn("target add", logged)

        # Offline validation of GPUI and iOS self-hosted setup and cleanup scripts.
        fixtures = []
        try:
            # GPUI isolation & cleanup (includes target, tmp, cef, cef-profile)
            with tempfile.TemporaryDirectory() as sandbox:
                iso = gpui_steps["Isolate self-hosted work and temp directories"]
                cleanup = gpui_steps["Clean up self-hosted work and temp directories"]
                self.assertEqual(iso["if"], "runner.environment != 'github-hosted'")
                self.assertEqual(cleanup["if"], "always() && runner.environment != 'github-hosted' && env.ORBIT_RUNNER_WORK_DIR != ''")
                gh_env = Path(sandbox) / "github_env"
                gh_env.write_text("")
                sibling = Path(subprocess.check_output(["mktemp", "-d", "/tmp/on.XXXXXXXX"], text=True).strip())
                fixtures.append(sibling)

                setup = subprocess.run(["bash", "-c", iso["run"]], capture_output=True, text=True,
                                       env={"PATH": "/usr/bin:/bin", "GITHUB_ENV": str(gh_env)})
                self.assertEqual(setup.returncode, 0, (setup.stdout, setup.stderr))
                exported = dict(line.split("=", 1) for line in gh_env.read_text().splitlines() if "=" in line)
                work_dir = Path(exported["ORBIT_RUNNER_WORK_DIR"])
                fixtures.append(work_dir)
                self.assertNotIn("CARGO_BUILD_JOBS", exported)
                self.assertEqual(exported["CARGO_TARGET_DIR"], str(work_dir / "target"))
                self.assertEqual(exported["TMPDIR"], str(work_dir / "tmp"))
                self.assertEqual(exported["CONN_GPUI_CEF_DIR"], str(work_dir / "cef"))
                self.assertEqual(exported["CONN_GPUI_CEF_PROFILE_DIR"], str(work_dir / "cef-profile"))
                self.assertRegex(str(work_dir), r"^/tmp/on\.[A-Za-z0-9]{8}$")
                for d in (work_dir, work_dir / "target", work_dir / "tmp", work_dir / "cef", work_dir / "cef-profile"):
                    self.assertEqual(stat.S_IMODE(os.lstat(d).st_mode), 0o700, d)
                (work_dir / "cef/runtime").write_text("x")
                (work_dir / "cef-profile/state").write_text("x")

                for val in (str(work_dir), str(work_dir), ""):
                    res = subprocess.run(["bash", "-c", cleanup["run"]], capture_output=True, text=True,
                                         env={"PATH": "/usr/bin:/bin", "ORBIT_RUNNER_WORK_DIR": val})
                    self.assertEqual(res.returncode, 0, (val, res.stdout, res.stderr))
                self.assertFalse(work_dir.exists())
                self.assertTrue(sibling.is_dir())

                symlink = Path(subprocess.check_output(["mktemp", "-d", "/tmp/on.XXXXXXXX"], text=True).strip())
                symlink.rmdir()
                symlink.symlink_to(sibling)
                fixtures.append(symlink)
                for bad in ("/tmp", "/tmp/on.1234567", f"/tmp/on.12345678/../{sibling.name}", str(symlink)):
                    res = subprocess.run(["bash", "-c", cleanup["run"]], capture_output=True, text=True,
                                         env={"PATH": "/usr/bin:/bin", "ORBIT_RUNNER_WORK_DIR": bad})
                    self.assertNotEqual(res.returncode, 0, (bad, res.stdout, res.stderr))
                    self.assertTrue(sibling.is_dir(), bad)

            # iOS isolation & cleanup (includes target, tmp, and conn/apps/ios/build/ConnCore.xcframework)
            with tempfile.TemporaryDirectory() as sandbox:
                iso = ios_steps["Isolate self-hosted work and temp directories"]
                cleanup = ios_steps["Clean up self-hosted work and temp directories"]
                self.assertEqual(iso["if"], "runner.environment != 'github-hosted'")
                self.assertEqual(iso.get("working-directory"), ".")
                self.assertEqual(cleanup["if"], "always() && runner.environment != 'github-hosted' && env.ORBIT_RUNNER_WORK_DIR != ''")
                self.assertEqual(cleanup.get("working-directory"), ".")
                gh_env = Path(sandbox) / "github_env"
                gh_env.write_text("")
                sibling = Path(subprocess.check_output(["mktemp", "-d", "/tmp/on.XXXXXXXX"], text=True).strip())
                fixtures.append(sibling)

                fake_repo = Path(sandbox) / "repo"
                xcf = fake_repo / "conn/apps/ios/build/ConnCore.xcframework"
                xcf.mkdir(parents=True)
                (xcf / "Info.plist").write_text("plist")

                setup = subprocess.run(["bash", "-c", iso["run"]], cwd=fake_repo, capture_output=True, text=True,
                                       env={"PATH": "/usr/bin:/bin", "GITHUB_ENV": str(gh_env)})
                self.assertEqual(setup.returncode, 0, (setup.stdout, setup.stderr))
                exported = dict(line.split("=", 1) for line in gh_env.read_text().splitlines() if "=" in line)
                work_dir = Path(exported["ORBIT_RUNNER_WORK_DIR"])
                fixtures.append(work_dir)
                self.assertNotIn("CARGO_BUILD_JOBS", exported)
                self.assertEqual(exported["CARGO_TARGET_DIR"], str(work_dir / "target"))
                self.assertEqual(exported["TMPDIR"], str(work_dir / "tmp"))
                self.assertRegex(str(work_dir), r"^/tmp/on\.[A-Za-z0-9]{8}$")
                for d in (work_dir, work_dir / "target", work_dir / "tmp"):
                    self.assertEqual(stat.S_IMODE(os.lstat(d).st_mode), 0o700, d)

                for val in (str(work_dir), str(work_dir), ""):
                    res = subprocess.run(["bash", "-c", cleanup["run"]], cwd=fake_repo, capture_output=True, text=True,
                                         env={"PATH": "/usr/bin:/bin", "ORBIT_RUNNER_WORK_DIR": val})
                    self.assertEqual(res.returncode, 0, (val, res.stdout, res.stderr))
                self.assertFalse(work_dir.exists())
                self.assertFalse(xcf.exists())
                self.assertFalse(xcf.parent.exists())
                self.assertTrue(sibling.is_dir())

                # Symlink refusal for XCFramework path and parent build directory.
                xcf.parent.mkdir(parents=True)
                xcf.symlink_to(sibling)
                res = subprocess.run(["bash", "-c", cleanup["run"]], cwd=fake_repo, capture_output=True, text=True,
                                     env={"PATH": "/usr/bin:/bin", "ORBIT_RUNNER_WORK_DIR": ""})
                self.assertNotEqual(res.returncode, 0)
                self.assertTrue(sibling.is_dir())
                xcf.unlink()
                xcf.parent.rmdir()
                xcf.parent.symlink_to(sibling)
                res = subprocess.run(["bash", "-c", cleanup["run"]], cwd=fake_repo, capture_output=True, text=True,
                                     env={"PATH": "/usr/bin:/bin", "ORBIT_RUNNER_WORK_DIR": ""})
                self.assertNotEqual(res.returncode, 0)
                self.assertTrue(sibling.is_dir())
        finally:
            for p in fixtures:
                p.unlink(missing_ok=True) if (p.is_symlink() or p.is_file()) else shutil.rmtree(p, ignore_errors=True)

    def test_self_hosted_mac_jobs_reset_workspace_before_checkout(self):
        """Every self-hosted macOS CI/build job empties $GITHUB_WORKSPACE (including .git) from
        runner.temp before actions/checkout so persistent runners never leak sparse-checkout or
        stale workspace state across jobs."""
        scripts = {}
        for wf_name, job_name in REVIEWED_SELF_HOSTED_RUNS_ON:
            steps = load(wf_name)["jobs"][job_name]["steps"]
            reset_idx = next(
                (i for i, s in enumerate(steps) if s.get("name") == "Reset self-hosted workspace"),
                None,
            )
            checkout_idx = next(
                (i for i, s in enumerate(steps) if str(s.get("uses", "")).startswith("actions/checkout@")),
                None,
            )
            with self.subTest(workflow=wf_name, job=job_name):
                self.assertIsNotNone(reset_idx, "missing Reset self-hosted workspace step")
                self.assertIsNotNone(checkout_idx, "missing actions/checkout step")
                self.assertLess(reset_idx, checkout_idx)
                step = steps[reset_idx]
                self.assertEqual(step.get("if"), "runner.environment != 'github-hosted'")
                self.assertEqual(step.get("working-directory"), "${{ runner.temp }}")
                for runner_env, expect in (("self-hosted", True), ("", True), ("github-hosted", False)):
                    self.assertEqual(
                        bool(eval_github_expression(step["if"], {"runner.environment": runner_env})),
                        expect,
                        runner_env,
                    )
                scripts[(wf_name, job_name)] = step["run"]

        # All nine jobs share the exact same reset script.
        self.assertEqual(len(set(scripts.values())), 1)
        reset_script = next(iter(scripts.values()))

        # Execute the real reset script against a simulated broken sparse-checkout workspace.
        with tempfile.TemporaryDirectory() as sandbox:
            root = Path(sandbox)
            runner_temp = root / "runner/_work/_temp"
            runner_ws = root / "runner/_work/orbit"
            ws = runner_ws / "orbit"
            outside = root / "outside-sentinel"
            runner_temp.mkdir(parents=True)
            ws.mkdir(parents=True)
            outside.mkdir()
            (outside / "keep.txt").write_text("do-not-delete")

            # Populate sparse git repo state, dotfiles, read-only subdir, and symlink to outside.
            subprocess.run(["git", "-C", str(ws), "init", "-q", "-b", "main"], check=True)
            subprocess.run(["git", "-C", str(ws), "config", "core.sparseCheckout", "true"], check=True)
            (ws / ".git/info/sparse-checkout").write_text("/conn/apps/server/\n")
            (ws / ".git/config.worktree").write_text("[core]\n\tsparseCheckout = false\n")
            (ws / ".env.stale").write_text("stale")
            (ws / "tracked.txt").write_text("stale")
            ro_dir = ws / "readonly-dir"
            ro_dir.mkdir()
            (ro_dir / "nested.txt").write_text("ro")
            ro_dir.chmod(0o500)
            (ws / "link-to-outside").symlink_to(outside)

            base_env = {
                "PATH": "/usr/bin:/bin",
                "GITHUB_WORKSPACE": str(ws),
                "RUNNER_WORKSPACE": str(runner_ws),
                "RUNNER_TEMP": str(runner_temp),
            }
            res = subprocess.run(["bash", "-c", reset_script], cwd=runner_temp, env=base_env,
                                 capture_output=True, text=True)
            self.assertEqual(res.returncode, 0, (res.stdout, res.stderr))
            self.assertTrue(ws.is_dir())
            self.assertEqual(os.listdir(ws), [])
            self.assertTrue((outside / "keep.txt").is_file())

            # Idempotent on an already-empty workspace.
            res2 = subprocess.run(["bash", "-c", reset_script], cwd=runner_temp, env=base_env,
                                  capture_output=True, text=True)
            self.assertEqual(res2.returncode, 0, (res2.stdout, res2.stderr))

            # Unsafe targets must all fail closed without deleting outside files.
            sym_ws = runner_ws / "sym-orbit"
            sym_ws.symlink_to(outside)
            sym_rw = root / "runner/_work/sym-rw"
            sym_rw.symlink_to(runner_ws)
            file_ws = runner_ws / "not-a-dir"
            file_ws.write_text("file")
            other_ws = root / "runner/_work/other/other"
            other_ws.mkdir(parents=True)
            (other_ws / "keep.txt").write_text("other")
            temp_sub = runner_temp / "sub"
            temp_sub.mkdir()
            (temp_sub / "keep.txt").write_text("temp")

            bad_cases = [
                ("empty workspace", {"GITHUB_WORKSPACE": ""}),
                ("root slash", {"GITHUB_WORKSPACE": "/"}),
                ("outside _work", {"GITHUB_WORKSPACE": str(outside), "RUNNER_WORKSPACE": ""}),
                ("_work itself", {"GITHUB_WORKSPACE": str(root / "runner/_work"), "RUNNER_WORKSPACE": ""}),
                ("_work/<repo> only", {"GITHUB_WORKSPACE": str(runner_ws), "RUNNER_WORKSPACE": ""}),
                ("_work/_temp", {"GITHUB_WORKSPACE": str(runner_temp), "RUNNER_WORKSPACE": ""}),
                ("_work/_temp/sub", {"GITHUB_WORKSPACE": str(temp_sub), "RUNNER_WORKSPACE": ""}),
                ("parent traversal", {"GITHUB_WORKSPACE": f"{runner_ws}/orbit/../../outside-sentinel"}),
                ("symlink workspace", {"GITHUB_WORKSPACE": str(sym_ws)}),
                ("file workspace", {"GITHUB_WORKSPACE": str(file_ws)}),
                ("outside RUNNER_WORKSPACE", {"GITHUB_WORKSPACE": str(other_ws), "RUNNER_WORKSPACE": str(runner_ws)}),
                ("symlink RUNNER_WORKSPACE", {"GITHUB_WORKSPACE": str(ws), "RUNNER_WORKSPACE": str(sym_rw)}),
            ]
            for label, overrides in bad_cases:
                with self.subTest(unsafe=label):
                    proc = subprocess.run(
                        ["bash", "-c", reset_script],
                        cwd=runner_temp,
                        env=base_env | overrides,
                        capture_output=True,
                        text=True,
                    )
                    self.assertNotEqual(proc.returncode, 0, (label, proc.stdout, proc.stderr))
            self.assertTrue((outside / "keep.txt").is_file())
            self.assertTrue((other_ws / "keep.txt").is_file())
            self.assertTrue((temp_sub / "keep.txt").is_file())

    def test_self_hosted_uncapped_build_jobs_and_per_home_rustup_lock(self):
        """Self-hosted macOS jobs impose no Cargo or Swift build-parallelism cap (using all cores)
        and use a per-$HOME rustup lock with stale-lock recovery."""
        cargo_jobs = (
            ("ci.yml", "macos-agent"),
            ("ci.yml", "release-agent-darwin"),
            ("conn-gpui-checks.yml", "macos"),
            ("conn-ios-checks.yml", "apple"),
            ("apple-signing-inputs.yml", "build-conn-server"),
            ("apple-signing-inputs.yml", "build-conn"),
            ("apple-signing-inputs.yml", "build-ios"),
            ("conn-server-release.yml", "macos"),
        )
        for wf_name, job_name in cargo_jobs:
            steps = {s.get("name"): s for s in load(wf_name)["jobs"][job_name]["steps"] if s.get("name")}
            iso = steps["Isolate self-hosted work and temp directories"]
            rust = steps["Verify pinned Rust toolchain"]
            with self.subTest(cargo_job=(wf_name, job_name)):
                self.assertEqual(iso["if"], "runner.environment != 'github-hosted'")
                self.assertNotIn("CARGO_BUILD_JOBS", iso["run"])
                self.assertNotIn("ORBIT_CI_BUILD_JOBS", iso["run"])
                self.assertNotIn("/tmp/orbit-nick-rustup.lock", rust["run"])
                self.assertIn('lock_dir="${HOME:?}/.orbit-ci-rustup.lock"', rust["run"])
                self.assertIn("kill -0", rust["run"])
                self.assertIn("-mmin +15", rust["run"])

        # macos-ipc.yml and apps/macos/scripts/test-ipc.sh impose no SwiftPM --jobs cap.
        ipc_steps = {s.get("name"): s for s in load("macos-ipc.yml")["jobs"]["swift"]["steps"] if s.get("name")}
        self.assertNotIn("Cap self-hosted build parallelism", ipc_steps)
        test_ipc = (ROOT / "apps/macos/scripts/test-ipc.sh").read_text()
        self.assertNotIn("ORBIT_SWIFT_BUILD_JOBS", test_ipc)
        self.assertNotIn("--jobs", test_ipc)
        self.assertIn('swift test --package-path "$package"', test_ipc)

        # Stale-lock recovery for per-$HOME rustup lock in ci.yml release-agent-darwin.
        rust_step = {s.get("name"): s for s in load("ci.yml")["jobs"]["release-agent-darwin"]["steps"] if s.get("name")}[
            "Verify pinned Rust toolchain"
        ]
        with tempfile.TemporaryDirectory() as tmp:
            fake_home = Path(tmp) / "home"
            cargo_bin = fake_home / ".cargo/bin"
            cargo_bin.mkdir(parents=True)
            state_dir = Path(tmp) / "state"
            state_dir.mkdir()
            gh_path = Path(tmp) / "github_path"
            gh_path.write_text("")
            # Spawn a short-lived process and wait for it to exit so we get a guaranteed dead PID.
            dead = subprocess.Popen(["true"])
            dead.wait()
            stale_lock = fake_home / ".orbit-ci-rustup.lock"
            stale_lock.mkdir()
            (stale_lock / "pid").write_text(f"{dead.pid}\n")

            rustup_stub = cargo_bin / "rustup"
            rustup_stub.write_text(
                "#!/usr/bin/env bash\n"
                "set -euo pipefail\n"
                f'STATE="{state_dir}"\n'
                'case "$1" in\n'
                '  toolchain) printf "rustc-aarch64-apple-darwin\\n" > "$STATE/components" ;;\n'
                '  component) [[ -f "$STATE/components" ]] && cat "$STATE/components" || exit 1 ;;\n'
                '  show) echo "1.100.1-aarch64-apple-darwin" ;;\n'
                'esac\n'
            )
            rustup_stub.chmod(0o755)
            rustc_stub = cargo_bin / "rustc"
            rustc_stub.write_text("#!/usr/bin/env bash\necho 'rustc 1.100.1 (stub)'\n")
            rustc_stub.chmod(0o755)

            proc = subprocess.run(
                ["bash", "-c", rust_step["run"]],
                cwd=ROOT,
                env={
                    "PATH": "/usr/bin:/bin",
                    "HOME": str(fake_home),
                    "GITHUB_PATH": str(gh_path),
                    "RUNNER_ENV": "self-hosted",
                },
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, (proc.stdout, proc.stderr))
            self.assertFalse(stale_lock.exists(), "stale lock should be recovered and cleaned up")
            self.assertTrue((state_dir / "components").is_file(), "toolchain install should have run")

    def test_conn_server_release_self_hosted_routing_and_isolation(self):
        """conn-server-release.yml macos and verify-signed route to orbit-nick only for trusted
        owner (nckrtl, id 18613261) or official orbit-nckrtl[bot] (id 331678173) workflow_dispatch
        or conn-server-v* tag pushes on hardimpactdev/orbit behind ORBIT_NICK_CI_ENABLED, isolate
        work under /tmp/on.XXXXXXXX, and clean up on always()."""
        wf = load("conn-server-release.yml")
        dispatch_base = {
            "vars.ORBIT_NICK_CI_ENABLED": "true",
            "github.repository": "hardimpactdev/orbit",
            "github.event_name": "workflow_dispatch",
            "github.ref": "refs/heads/main",
            "github.ref_type": "branch",
            "github.actor": "nckrtl",
            "github.actor_id": "18613261",
            "github.triggering_actor": "nckrtl",
            "github.event.sender.type": "User",
            "github.event.sender.id": 18613261,
        }
        tag_push_base = dispatch_base | {
            "github.event_name": "push",
            "github.ref": "refs/tags/conn-server-v0.8.0",
            "github.ref_type": "tag",
        }
        bot_dispatch_base = dispatch_base | {
            "github.actor": "orbit-nckrtl[bot]",
            "github.actor_id": "331678173",
            "github.triggering_actor": "orbit-nckrtl[bot]",
            "github.event.sender.type": "Bot",
            "github.event.sender.login": "orbit-nckrtl[bot]",
            "github.event.sender.id": 331678173,
        }
        bot_tag_push_base = bot_dispatch_base | {
            "github.event_name": "push",
            "github.ref": "refs/tags/conn-server-v0.8.0",
            "github.ref_type": "tag",
        }
        negatives = [
            ("flag missing", {k: v for k, v in dispatch_base.items() if k != "vars.ORBIT_NICK_CI_ENABLED"}),
            ("flag false", dispatch_base | {"vars.ORBIT_NICK_CI_ENABLED": "false"}),
            ("bot flag false", bot_dispatch_base | {"vars.ORBIT_NICK_CI_ENABLED": "false"}),
            ("fork repo", dispatch_base | {"github.repository": "outsider/orbit"}),
            ("fork tag push", tag_push_base | {"github.repository": "outsider/orbit"}),
            ("bot fork dispatch", bot_dispatch_base | {"github.repository": "outsider/orbit"}),
            ("bot fork tag push", bot_tag_push_base | {"github.repository": "outsider/orbit"}),
            ("other human actor", dispatch_base | {"github.actor": "other", "github.actor_id": "42424242", "github.triggering_actor": "other", "github.event.sender.id": 42424242}),
            ("mismatched triggering_actor", dispatch_base | {"github.triggering_actor": "other"}),
            ("wrong sender.id", dispatch_base | {"github.event.sender.id": 42424242}),
            ("bot sender.type on human", dispatch_base | {"github.event.sender.type": "Bot"}),
            ("bot mismatched human triggering_actor", bot_dispatch_base | {"github.triggering_actor": "nckrtl"}),
            ("bot wrong actor_id", bot_dispatch_base | {"github.actor_id": "331678174"}),
            ("bot App ID 5011494", bot_dispatch_base | {"github.actor_id": "5011494", "github.event.sender.id": 5011494}),
            ("bot installation ID 164772419", bot_dispatch_base | {"github.actor_id": "164772419", "github.event.sender.id": 164772419}),
            ("bot User sender.type", bot_dispatch_base | {"github.event.sender.type": "User"}),
            ("bot wrong sender.login", bot_dispatch_base | {"github.event.sender.login": "dependabot[bot]"}),
            ("bot wrong sender.id", bot_dispatch_base | {"github.event.sender.id": 331678174}),
            ("bot branch push to main", bot_tag_push_base | {"github.ref": "refs/heads/main", "github.ref_type": "branch"}),
            ("bot unrelated tag push", bot_tag_push_base | {"github.ref": "refs/tags/v1.0.0"}),
            ("bot pull_request", bot_dispatch_base | {"github.event_name": "pull_request"}),
            ("github-merge-queue[bot] tag", tag_push_base | {"github.actor": "github-merge-queue[bot]", "github.actor_id": "118344674", "github.triggering_actor": "github-merge-queue[bot]", "github.event.sender.type": "Bot", "github.event.sender.login": "github-merge-queue[bot]", "github.event.sender.id": 118344674}),
            ("dependabot tag", tag_push_base | {"github.actor": "dependabot[bot]", "github.actor_id": "49699333", "github.triggering_actor": "dependabot[bot]", "github.event.sender.type": "Bot", "github.event.sender.login": "dependabot[bot]", "github.event.sender.id": 49699333}),
            ("branch push to main", tag_push_base | {"github.ref": "refs/heads/main", "github.ref_type": "branch"}),
            ("unrelated tag push", tag_push_base | {"github.ref": "refs/tags/v1.0.0"}),
            ("branch ref_type on tag ref", tag_push_base | {"github.ref_type": "branch"}),
            ("pull_request", dispatch_base | {"github.event_name": "pull_request"}),
            ("pull_request_target", dispatch_base | {"github.event_name": "pull_request_target"}),
            ("merge_group", dispatch_base | {"github.event_name": "merge_group"}),
            ("schedule", dispatch_base | {"github.event_name": "schedule"}),
            ("empty metadata", {}),
        ]
        fixtures = []
        try:
            for job_name in ("macos", "verify-signed"):
                job = wf["jobs"][job_name]
                expr = job["runs-on"]
                self.assertEqual(expr, ORBIT_NICK_RELEASE_RUNS_ON, job_name)
                self.assertEqual(str(eval_github_expression(expr, dispatch_base)), "orbit-nick", job_name)
                self.assertEqual(str(eval_github_expression(expr, tag_push_base)), "orbit-nick", job_name)
                self.assertEqual(str(eval_github_expression(expr, bot_dispatch_base)), "orbit-nick", job_name)
                self.assertEqual(str(eval_github_expression(expr, bot_tag_push_base)), "orbit-nick", job_name)
                self.assertEqual(
                    str(eval_github_expression(
                        expr,
                        bot_tag_push_base | {
                            "github.actor": "ORBIT-NCKRTL[BOT]",
                            "github.triggering_actor": "Orbit-Nckrtl[bot]",
                            "github.event.sender.login": "ORBIT-NCKRTL[BOT]",
                        },
                    )),
                    "orbit-nick",
                    job_name,
                )
                for label, ctx in negatives:
                    with self.subTest(job=job_name, label=label):
                        self.assertEqual(str(eval_github_expression(expr, ctx)), "xcode-27", label)

                steps = {s.get("name"): s for s in job["steps"] if s.get("name")}
                iso = steps["Isolate self-hosted work and temp directories"]
                cleanup = steps["Clean up self-hosted work and temp directories"]
                self.assertEqual(iso["if"], "runner.environment != 'github-hosted'")
                self.assertEqual(iso.get("working-directory"), ".")
                self.assertEqual(cleanup["if"], "always() && runner.environment != 'github-hosted' && env.ORBIT_RUNNER_WORK_DIR != ''")
                self.assertEqual(cleanup.get("working-directory"), ".")

                with tempfile.TemporaryDirectory() as sandbox:
                    gh_env = Path(sandbox) / "github_env"
                    gh_path = Path(sandbox) / "github_path"
                    gh_env.write_text("")
                    gh_path.write_text("")
                    fake_repo = Path(sandbox) / "repo"
                    (fake_repo / "conn/apps/server/dist").mkdir(parents=True)
                    (fake_repo / "conn/apps/server/dist/artifact.zip").write_text("zip")
                    sibling = Path(subprocess.check_output(["mktemp", "-d", "/tmp/on.XXXXXXXX"], text=True).strip())
                    fixtures.append(sibling)

                    setup = subprocess.run(
                        ["bash", "-c", iso["run"]],
                        cwd=fake_repo,
                        capture_output=True,
                        text=True,
                        env={"PATH": "/usr/bin:/bin", "GITHUB_ENV": str(gh_env), "GITHUB_PATH": str(gh_path)},
                    )
                    self.assertEqual(setup.returncode, 0, (job_name, setup.stdout, setup.stderr))
                    exported = dict(line.split("=", 1) for line in gh_env.read_text().splitlines() if "=" in line)
                    work_dir = Path(exported["ORBIT_RUNNER_WORK_DIR"])
                    fixtures.append(work_dir)
                    self.assertRegex(str(work_dir), r"^/tmp/on\.[A-Za-z0-9]{8}$")
                    self.assertEqual(exported["TMPDIR"], str(work_dir / "tmp"))
                    expected_subdirs = [work_dir, work_dir / "tmp"]
                    if job_name == "macos":
                        self.assertEqual(exported["CARGO_TARGET_DIR"], str(work_dir / "target"))
                        self.assertNotIn("CARGO_BUILD_JOBS", exported)
                        expected_subdirs.append(work_dir / "target")
                    else:
                        expected_subdirs.extend([work_dir / "unsigned", work_dir / "signed"])
                    for d in expected_subdirs:
                        self.assertEqual(stat.S_IMODE(os.lstat(d).st_mode), 0o700, d)

                    for val in (str(work_dir), str(work_dir), ""):
                        res = subprocess.run(
                            ["bash", "-c", cleanup["run"]],
                            cwd=fake_repo,
                            capture_output=True,
                            text=True,
                            env={"PATH": "/usr/bin:/bin", "ORBIT_RUNNER_WORK_DIR": val},
                        )
                        self.assertEqual(res.returncode, 0, (job_name, val, res.stdout, res.stderr))
                    self.assertFalse(work_dir.exists())
                    self.assertTrue(sibling.is_dir())
                    if job_name == "macos":
                        self.assertFalse((fake_repo / "conn/apps/server/dist").exists())

                    symlink = Path(subprocess.check_output(["mktemp", "-d", "/tmp/on.XXXXXXXX"], text=True).strip())
                    symlink.rmdir()
                    symlink.symlink_to(sibling)
                    fixtures.append(symlink)
                    for bad in ("/tmp", "/tmp/on.1234567", f"/tmp/on.12345678/../{sibling.name}", str(symlink)):
                        res = subprocess.run(
                            ["bash", "-c", cleanup["run"]],
                            cwd=fake_repo,
                            capture_output=True,
                            text=True,
                            env={"PATH": "/usr/bin:/bin", "ORBIT_RUNNER_WORK_DIR": bad},
                        )
                        self.assertNotEqual(res.returncode, 0, (job_name, bad, res.stdout, res.stderr))
                        self.assertTrue(sibling.is_dir(), bad)
        finally:
            for p in fixtures:
                p.unlink(missing_ok=True) if (p.is_symlink() or p.is_file()) else shutil.rmtree(p, ignore_errors=True)

    def test_apple_jobs_run_on_macos_27_and_target_27(self):
        """Only the latest Apple releases: every GitHub-hosted Apple job runs on xcode-27 (GitHub's GA
        macOS 27 arm64 image) — with the nine reviewed self-hosted macOS CI/release jobs opting into
        orbit-nick only under their reviewed expressions — checks that it got macOS 27
        with the macOS 27 SDK, and keeps compiled caches to 27. The apps' minimums are 27.0."""
        for label in ("xcode-26", "xcode-27-large", "xcode-latest", "xcode-27 ", "orbit-mini-vm", "orbit-nick", "orbit-studio"):
            self.assertIsNone(HOSTED_RUNNER_RE.fullmatch(label), label)
        apple = []
        for path in sorted(WORKFLOWS.glob("*.yml")):
            for name, job in (load(path.name).get("jobs") or {}).items():
                runner = str(job.get("runs-on", ""))
                with self.subTest(f"{path.name} {name}"):
                    self.assertFalse(runner.startswith("macos-"), "Apple jobs run on xcode-27")
                    if (path.name, name) in REVIEWED_SELF_HOSTED_RUNS_ON and "'xcode-27'" in REVIEWED_SELF_HOSTED_RUNS_ON[(path.name, name)]:
                        self.assertEqual(runner, REVIEWED_SELF_HOSTED_RUNS_ON[(path.name, name)])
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
        self.assertEqual(apple, ["apple-signing-inputs.yml build-conn-server", "apple-signing-inputs.yml build-conn",
                                 "apple-signing-inputs.yml build-orbit", "apple-signing-inputs.yml build-remote-control",
                                 "apple-signing-inputs.yml build-ios",
                                 "ci.yml macos-agent", "ci.yml screen-helpers", "ci.yml release-agent-darwin", "conn-gpui-checks.yml macos",
                                 "conn-ios-checks.yml apple", "conn-server-release.yml macos",
                                 "conn-server-release.yml verify-signed",
                                 "macos-cache-warmup.yml gpui-cache", "macos-cache-warmup.yml ios-cache",
                                 "macos-ipc.yml swift"])
        self.assertEqual(yaml.safe_load((ROOT / ".github/actionlint.yaml").read_text())["self-hosted-runner"]["labels"],
                         ["ubuntu-26.04", "xcode-27", "orbit-nick", "orbit-studio", "orbit-proof"])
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
        for name in ("conn-server-checks.yml", "conn-server-ci.yml", "conn-gpui-checks.yml",
                     "conn-ios-checks.yml", "conn-checks.yml", "macos-ipc.yml"):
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
                    if uses.startswith("Swatinem/rust-cache@"):
                        with self.subTest(workflow=name, job=job_name, rust_cache=True):
                            self.assertIn("!inputs.cold", step["if"])
                    if step.get("name") == "Reuse warm self-hosted check target":
                        with self.subTest(workflow=name, job=job_name, warm_target=True):
                            self.assertIn("!inputs.cold", step["if"])
                            self.assertIn("runner.environment == 'self-hosted'", step["if"])
        # Release and Apple signing jobs must never reuse PR-writable warm target directories.
        for name, job_name in (
            ("ci.yml", "release-binaries"),
            ("ci.yml", "release-agent-darwin"),
            ("apple-signing-inputs.yml", "build-conn-server"),
            ("apple-signing-inputs.yml", "build-conn"),
            ("apple-signing-inputs.yml", "build-orbit"),
            ("apple-signing-inputs.yml", "build-ios"),
            ("conn-server-release.yml", "macos"),
            ("conn-server-release.yml", "verify-signed"),
        ):
            with self.subTest(release_isolated=(name, job_name)):
                text = str(load(name)["jobs"][job_name])
                self.assertNotIn("orbit-ci-pr-target", text)
        for job_name, job in self.jobs.items():
            for step in job.get("steps", []):
                if step.get("name") == "Reuse warm self-hosted check target":
                    with self.subTest(job=job_name, warm_target=True):
                        self.assertIn(job_name, {"rust", "rust-clippy", "nats", "macos-agent"})
                        self.assertIn("needs.plan.outputs.clean != 'true'", step["if"])
                        self.assertIn("runner.environment == 'self-hosted'", step["if"])
                if step.get("uses", "").startswith("Swatinem/rust-cache@"):
                    # What an admitted push builds can also be cold for a push it covers.
                    owner = "admission" if job_name in gate.RELEASE_JOBS else "plan"
                    with self.subTest(job=job_name):
                        if job_name in {"release-binaries", "release-agent-darwin", "macos-agent"}:
                            self.assertEqual(
                                step.get("if"),
                                f"needs.{owner}.outputs.clean != 'true' && runner.environment == 'github-hosted'",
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
                                        f"needs.{owner}.outputs.clean": clean,
                                        "runner.environment": runner_env,
                                    })),
                                    expect,
                                    (clean, runner_env),
                                )
                        else:
                            self.assertEqual(step.get("if"), f"needs.{owner}.outputs.clean != 'true'")
            if "uses" in job and "cold" in ((load(job["uses"].rsplit("/", 1)[1])["on"]["workflow_call"] or {}).get("inputs") or {}):
                with self.subTest(job=job_name):
                    self.assertEqual(job["with"]["cold"], "${{ needs.plan.outputs.clean == 'true' }}")

    def test_conn_ios_builds_and_tests_without_design_kit(self):
        workflow = load("conn-ios-checks.yml")
        text = (WORKFLOWS / "conn-ios-checks.yml").read_text()
        self.assertEqual(set(workflow["jobs"]), {"bindings", "apple", "checks"})
        self.assertEqual(set(workflow["jobs"]["checks"]["needs"]), {"bindings", "apple"})
        self.assertIn("GITHUB_STEP_SUMMARY", text)
        self.assertNotIn("Not proved here", text)
        self.assertIn("ios-bindings.sh --check", text)
        self.assertNotIn("designkit_free.py", text)
        self.assertIn("xcodebuild", text)
        self.assertIn("-only-testing:ConnTests", text)
        self.assertIn("bootstatus", text)
        # Nothing references design-kit anywhere in workflow steps.
        for job in workflow["jobs"].values():
            for step in job.get("steps", []):
                self.assertNotIn("design-kit", str(step.get("with", "")).lower())
                self.assertNotIn("design-kit", step.get("run", "").lower())
        self.assertEqual(text.count("actions/checkout@"), 2)

    def test_conn_workflows_read_conn_paths(self):
        for name in ("apple-signing-inputs.yml", "conn-server-checks.yml", "conn-server-ci.yml", "conn-gpui-checks.yml",
                     "conn-checks.yml", "conn-ios-checks.yml"):
            text = (WORKFLOWS / name).read_text()
            with self.subTest(name):
                for folder in re.findall(r"(?:working-directory|manifest-path):\s*(\S+)", text):
                    if "${{" in folder or folder == ".":
                        continue
                    if name == "apple-signing-inputs.yml" and folder == "apps/remote-control":
                        continue
                    self.assertTrue(folder.startswith(("conn", "contracts", "crates/", "fixtures/")), folder)
                for line in re.findall(r"hashFiles\('([^']+)'\)", text):
                    self.assertTrue(line.startswith("conn/"), line)
                    self.assertTrue((ROOT / line).exists(), line)
        checkout = next(
            s for s in load("conn-server-checks.yml")["jobs"]["check"]["steps"]
            if str(s.get("uses", "")).startswith("actions/checkout@")
        )
        # The whole tree, so the release tools' runner rules read every workflow
        # (workflows.test.mjs fails on a missing one).
        self.assertNotIn("sparse-checkout", checkout["with"])

    def test_conn_cargo_runs_inside_its_workspace(self):
        # Cargo reads .cargo/config.toml and rustup reads rust-toolchain.toml from the current
        # directory upward, not from --manifest-path. A Conn cargo call at the repository root
        # loses conn/.cargo/config.toml (LIBSQLITE3_FLAGS=-DSQLITE_WITHOUT_ZONEMALLOC, which
        # sqlite_across_cef needs) and builds with Orbit's toolchain.
        for name in ("apple-signing-inputs.yml", "conn-server-checks.yml", "conn-server-ci.yml", "conn-gpui-checks.yml",
                     "conn-checks.yml", "conn-ios-checks.yml"):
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
                        if job_name == "build-remote-control":
                            self.assertEqual(folder, "apps/remote-control")
                            self.assertNotIn("--manifest-path", run)
                            continue
                        self.assertTrue(folder.startswith(("conn", "contracts")) or re.match(r"\s*cd\s+\S*conn", run),
                                        f"cargo runs at {folder}")
                        self.assertNotRegex(run, r"--manifest-path\s+\S*conn/")

    def test_hub_api_contract_and_contracts_jobs(self):
        document = load("conn-checks.yml")
        jobs = document["jobs"]
        self.assertIn("contracts", document["on"]["workflow_call"]["inputs"])
        api = {step.get("name"): step for step in jobs["api"]["steps"]}
        checker = api["Hub API contract, served document to generated client"]
        # Plain cargo (CI=true), from the repository root.
        self.assertEqual((checker.get("working-directory"), checker["env"]), (".", {"CI": "true"}))
        self.assertIn("contracts/check-hub-api.sh --keep-routes", checker["run"])
        self.assertIn("pipefail", checker["run"])
        # contracts/ too: step 0 builds the exporter there with that workspace's pin.
        self.assertIn("for dir in . contracts conn conn/apps/server; do", api["Install the pinned toolchains"]["run"])
        self.assertIn("monorepo/check.py api-drift", api["Operations against docs/openapi.json (report)"]["run"])
        self.assertNotIn("--manifest-path crates/conn-hub-api", (WORKFLOWS / "conn-checks.yml").read_text())
        steps = {step.get("name"): step for step in jobs["contracts"]["steps"]}
        self.assertEqual(jobs["contracts"]["if"], "inputs.contracts")
        self.assertIn("for dir in . contracts conn conn/apps/gpui conn/apps/server; do",
                      steps["Install the pinned toolchains"]["run"])
        for name in ("fmt", "clippy", "test"):
            self.assertEqual(steps[name]["working-directory"], "contracts", name)
        # The exporter's offline shape proofs: after the tests, the locked crates fetched first.
        names = list(steps)
        shape = steps["Exporter shape proofs (contracts/hub-openapi/check-shape.sh)"]
        self.assertLess(names.index("test"), names.index(shape["name"]))
        self.assertEqual((shape["working-directory"], shape["env"]), ("contracts", {"CI": "true"}))
        self.assertLess(shape["run"].index("cargo fetch --locked"), shape["run"].index("hub-openapi/check-shape.sh"))
        self.assertIn("pipefail", shape["run"])
        self.assertTrue((ROOT / "contracts/hub-openapi/check-shape.sh").exists())
        self.assertIn("contracts/check_boundaries.py", steps["Cargo dependency boundaries"]["run"])
        self.assertIn("contracts/test_check_boundaries.py", steps["Boundary check unit tests"]["run"])
        self.assertIn("contracts", jobs["checks"]["needs"])
        self.assertIn('require "$CONTRACTS" "$WANT_CONTRACTS"', jobs["checks"]["steps"][0]["run"])
        self.assertIn("api-negative", jobs["checks"]["needs"])
        self.assertIn('require "$API_NEGATIVE" "$WANT_API_NEGATIVE"', jobs["checks"]["steps"][0]["run"])
        self.assertEqual(jobs["api-negative"]["runs-on"], "ubuntu-24.04")
        self.assertEqual(jobs["api-negative"]["if"], "inputs.hub_api")
        self.assertIn("--only-routes", api["Hub API negative proof (exported route catalogue)"]["run"])
        api_neg = {step.get("name"): step for step in jobs["api-negative"]["steps"]}
        self.assertIn("--skip-routes", api_neg["Hub API negative proofs (real callers and previous consumers)"]["run"])
        # Every pin a step installs exists, and every folder a step names is real.
        for folder in (".", "conn", "conn/apps/server", "contracts", "conn/apps/gpui"):
            self.assertTrue((ROOT / folder / "rust-toolchain.toml").exists(), folder)
        for script in ("contracts/check-hub-api.sh", "contracts/check_boundaries.py",
                       "contracts/test_check_boundaries.py"):
            self.assertTrue((ROOT / script).exists(), script)
        self.assertEqual(self.jobs["conn-checks"]["with"]["contracts"],
                         "${{ needs.plan.outputs.conn_contracts == 'true' }}")

    def test_every_pull_request_runs_the_naming_audit(self):
        """In the job `plan.outputs` always selects, so no path rule can skip it, with nothing that lets it pass."""
        lint = self.ci["jobs"]["lint"]
        steps = {step.get("run"): step for step in lint["steps"]}
        for command in ("python3 -m unittest contracts/test_check_naming_audit.py",
                        "python3 -I contracts/check_naming_audit.py"):
            self.assertEqual(steps[command], {"run": command})
            self.assertTrue((ROOT / command.split()[-1]).exists(), command)
        self.assertNotIn("continue-on-error", lint)
        # Right after the checkout, so a refused name fails in seconds.
        self.assertTrue(lint["steps"][0]["uses"].startswith("actions/checkout@"))
        self.assertEqual([step.get("run") for step in lint["steps"][1:3]],
                         ["python3 -m unittest contracts/test_check_naming_audit.py",
                          "python3 -I contracts/check_naming_audit.py"])

    def test_only_the_plan_jobs_planners_use_the_images_cargo(self):
        """Each planner run can fall back to the pinned toolchains (test_ci_resilience.py); no other job may skip them.
        Admission plans what an admitted push builds, so it is a plan job as well."""
        planners = re.compile(r"python3 tools/(?:ci-plan/(?:plan|apple_signing_plan)\.py|main_deploy_ready\.py)")
        plan = "\n".join(step.get("run", "") for step in self.ci["jobs"]["plan"]["steps"])
        found = [line for line in plan.splitlines() if planners.search(line)]
        self.assertEqual(len(found), 4)
        admission = "\n".join(step.get("run", "") for step in self.ci["jobs"]["admission"]["steps"])
        # The wait itself reads no Cargo graph, and a second attempt with another toolchain would only wait again.
        wait = "python3 tools/main_deploy_ready.py --admit | tee"
        self.assertEqual(admission.count(wait), 1)
        found += [line for line in admission.splitlines() if planners.search(line) and wait not in line]
        self.assertEqual(len(found), 6)
        for line in found:
            self.assertRegex(line.strip(), r'^("\$planner"|tools/ci-plan/image-cargo\.sh) python3 ')
        self.assertIn("planner=tools/ci-plan/image-cargo.sh\n", plan)
        self.assertTrue(os.access(ROOT / "tools/ci-plan/image-cargo.sh", os.X_OK))
        self.assertNotIn("RUSTUP_TOOLCHAIN", (WORKFLOWS / "ci.yml").read_text())
        for path in WORKFLOWS.glob("*.yml"):
            for name, job in (load(path.name).get("jobs") or {}).items():
                if (path.name, name) not in (("ci.yml", "plan"), ("ci.yml", "admission")):
                    self.assertNotIn("image-cargo.sh", str(job), (path.name, name))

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
        self.assertEqual(bun["with"]["bun-version-file"], "conn/apps/gpui/panels/linked-items/package.json")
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
        for name in ("apple-signing-inputs.yml", "conn-server-checks.yml", "conn-server-ci.yml", "conn-gpui-checks.yml",
                     "conn-checks.yml", "conn-ios-checks.yml"):
            with self.subTest(name):
                self.assertEqual(load(name)["env"]["RUST_TOOLCHAIN"], pin)
        core = re.search(r'channel = "([^"]+)"', (ROOT / "conn/rust-toolchain.toml").read_text())[1]
        self.assertEqual(load("conn-ios-checks.yml")["env"]["RUST_TOOLCHAIN"], core)
        self.assertEqual(load("conn-server-release.yml")["env"]["RUST_TOOLCHAIN"], pin)
        check = (ROOT / "conn/apps/server/tools/check.sh").read_text()
        self.assertIn('"$root"/.github/workflows/conn-server-{ci,checks,release}.yml', check)
        self.assertFalse((ROOT / "conn/.github/workflows").exists())

    def test_apple_signing_inputs_workflow_contract_and_guards(self):
        """apple-signing-inputs.yml is workflow_call-only, called solely by ci.yml on green
        hardimpactdev/orbit main pushes after verdict, uses minimal per-job permissions with no
        checkout on attest/verify, never writes to release-* or builds-main, never uses secrets
        or self-hosted runners, and matches the Hub integration contract verbatim."""
        import apple_signing_plan as asp
        import release_selection as rs

        wf = load("apple-signing-inputs.yml")
        text = (WORKFLOWS / "apple-signing-inputs.yml").read_text()
        self.assertEqual(set(wf["on"]), {"workflow_call"})
        self.assertEqual(wf["permissions"], {})
        self.assertIsNone(re.search(r"\$\{\{[^}]*secrets\.", text))
        self.assertNotIn("overwrite: true", text)
        self.assertIn(".github/workflows/apple-signing-inputs.yml", github.TRUSTED)
        self.assertIn(".github/workflows/apple-signing-inputs.yml", surfaces.TRUSTED_PREFIXES)

        # Caller wiring in ci.yml.
        caller = self.jobs["apple-signing-inputs"]
        self.assertEqual(caller["name"], asp.CALLER_JOB_NAME)
        self.assertEqual(caller["uses"], "./.github/workflows/apple-signing-inputs.yml")
        self.assertNotIn("secrets", caller)
        self.assertEqual(set(caller["needs"]), {"plan", "verdict", "admission", "release-agent-darwin"})
        self.assertIn("apple-signing-inputs", self.jobs["required"]["needs"])
        self.assertNotIn("apple-signing-inputs", self.jobs["verdict"]["needs"])
        declared = wf["on"]["workflow_call"]["inputs"]
        self.assertEqual(set(caller["with"]) - set(declared), set())

        # Every action uses a full 40-char commit SHA pin.
        for job_name, job in wf["jobs"].items():
            for step in job["steps"]:
                uses = step.get("uses")
                if uses:
                    self.assertRegex(uses, r"^[^@]+@[0-9a-f]{40}$", (job_name, uses))

        # Exact job names, runner isolation, permissions, no-checkout attest/verify, and artifact names.
        jobs = wf["jobs"]
        self.assertEqual(
            set(jobs),
            {
                "build-conn-server", "attest-conn-server", "verify-conn-server",
                "attest-agent", "verify-agent",
                "build-conn", "attest-conn", "verify-conn",
                "build-orbit", "attest-orbit", "verify-orbit",
                "build-remote-control", "attest-remote-control", "verify-remote-control",
                "build-ios", "attest-ios", "verify-ios",
            },
        )
        for job_name, job in jobs.items():
            if job_name.startswith("build-"):
                expected_runs_on = (
                    "xcode-27" if job_name == "build-remote-control" else
                    ORBIT_STUDIO_RUNS_ON
                )
                self.assertEqual(job["runs-on"], expected_runs_on, job_name)
                self.assertEqual(job["permissions"], {"contents": "read"}, job_name)
            elif job_name.startswith("attest-"):
                self.assertEqual(job["runs-on"], "ubuntu-24.04", job_name)
                self.assertEqual(job["permissions"], {"id-token": "write", "attestations": "write"}, job_name)
                self.assertFalse(any(str(s.get("uses", "")).startswith("actions/checkout@") for s in job["steps"]), job_name)
            elif job_name.startswith("verify-"):
                self.assertEqual(job["runs-on"], "ubuntu-24.04", job_name)
                self.assertEqual(job["permissions"], {"attestations": "read", "actions": "read"}, job_name)
                self.assertFalse(any(str(s.get("uses", "")).startswith("actions/checkout@") for s in job["steps"]), job_name)
            # No job in apple-signing-inputs ever uploads a release-* artifact.
            for step in job["steps"]:
                if str(step.get("uses", "")).startswith("actions/upload-artifact@"):
                    art_name = step["with"]["name"]
                    self.assertFalse(art_name.startswith("release-"), (job_name, art_name))
                    if job_name.startswith("verify-"):
                        self.assertIn("${{ github.run_id }}-${{ github.run_attempt }}", art_name)
                        self.assertTrue(art_name.startswith("apple-signing-verified-"), (job_name, art_name))
                    else:
                        self.assertTrue(art_name.startswith("apple-signing-stage-"), (job_name, art_name))

        # Exact contract alignment with apple_signing_plan.TARGETS.
        prefix = f"{asp.CALLER_JOB_NAME} / "
        for target, (build_key, attest_key, verify_key) in (
            (rs.CONN_SERVER_DARWIN, ("build-conn-server", "attest-conn-server", "verify-conn-server")),
            (rs.AGENT_DARWIN, (None, "attest-agent", "verify-agent")),
            (rs.CONN_MACOS, ("build-conn", "attest-conn", "verify-conn")),
            (rs.REMOTE_CONTROL, ("build-remote-control", "attest-remote-control", "verify-remote-control")),
            (rs.ORBIT_MACOS, ("build-orbit", "attest-orbit", "verify-orbit")),
            (rs.CONN_IOS, ("build-ios", "attest-ios", "verify-ios")),
        ):
            spec = asp.TARGETS[target]
            if build_key:
                self.assertEqual(prefix + jobs[build_key]["name"], spec["build_job"])
            else:
                self.assertEqual(self.jobs["release-agent-darwin"]["name"], spec["build_job"])
            self.assertEqual(prefix + jobs[attest_key]["name"], spec["attest_job"])
            self.assertEqual(prefix + jobs[verify_key]["name"], spec["verify_job"])
            verify_step_names = [s.get("name") for s in jobs[verify_key]["steps"]]
            for expected_step in spec["verify_steps"]:
                self.assertIn(expected_step, verify_step_names, (target, expected_step))
            upload_step = next(
                s for s in jobs[verify_key]["steps"]
                if str(s.get("uses", "")).startswith("actions/upload-artifact@")
            )
            self.assertEqual(
                upload_step["with"]["name"],
                f"{spec['verified_artifact_prefix']}-${{{{ github.run_id }}}}-${{{{ github.run_attempt }}}}",
            )
            # The stage artifact the build job uploads is the one both later jobs read.
            if build_key:
                for key, action in ((build_key, "upload"), (attest_key, "download"), (verify_key, "download")):
                    self.assertEqual(
                        [s["with"]["name"] for s in jobs[key]["steps"]
                         if str(s.get("uses", "")).startswith(f"actions/{action}-artifact@")],
                        [f"{spec['stage_artifact_prefix']}-${{{{ github.run_id }}}}-${{{{ github.run_attempt }}}}"],
                        key,
                    )

        # The Hub's contracts (signing.rs) hold the live names.
        hub = SIGNING_RS.read_text()
        for target, spec in asp.TARGETS.items():
            if target == rs.CONN_IOS:  # a Hub release pipeline names it, not signing.rs
                continue
            for name in (spec["build_job"], spec["attest_job"], spec["verify_job"], *spec["verify_steps"],
                         spec["verified_artifact_prefix"], spec.get("unpinned_bootstrap_step")):
                if name is not None:
                    self.assertIn(f'"{name}"', hub, target)

        # Every job's `if:` refuses PRs, merge groups, dispatches, tags, non-main branches, and forks.
        for job_name, job in jobs.items():
            target_flag = (
                "conn_server" if job_name.endswith("-conn-server") else
                "agent" if job_name.endswith("-agent") else
                "remote_control" if "remote-control" in job_name else
                "orbit" if "orbit" in job_name else
                "ios" if job_name.endswith("-ios") else
                "conn"
            )
            good = {
                "github.event_name": "push",
                "github.ref": "refs/heads/main",
                "github.repository": "hardimpactdev/orbit",
                f"inputs.{target_flag}": True,
            }
            self.assertTrue(bool(eval_github_expression(job["if"], good)), job_name)
            for label, override in (
                ("flag false", {f"inputs.{target_flag}": False}),
                ("PR", {"github.event_name": "pull_request"}),
                ("merge_group", {"github.event_name": "merge_group", "github.ref": "refs/heads/gh-readonly-queue/main/pr-1"}),
                ("workflow_dispatch", {"github.event_name": "workflow_dispatch"}),
                ("feature branch", {"github.ref": "refs/heads/feature"}),
                ("tag push", {"github.ref": "refs/tags/conn-server-v0.7.7"}),
                ("fork repo", {"github.repository": "fork/orbit"}),
            ):
                self.assertFalse(bool(eval_github_expression(job["if"], good | override)), (job_name, label))

        # Existing Conn Server publication gate stays off.
        release_lib = (ROOT / "conn/apps/server/tools/release/release-lib.mjs").read_text()
        self.assertIn("export const PUBLISH_APPROVED = false;", release_lib)

    def test_polar_wires_through_apple_signing_inputs_without_legacy_marker(self):
        """Polar (conn-ios-arm64) now routes through apple-signing-inputs.yml (`ios` input)
        and removes the obsolete `Authorize verified Polar build` marker step from Required checks
        so pre-PR2 Hubs gracefully see PolarDiscovery::None instead of launching a doomed VM."""
        # Plan output and non-main fallback emit apple_deliver_polar.
        self.assertEqual(
            self.jobs["plan"]["outputs"]["apple_deliver_polar"],
            "${{ steps.apple_signing_plan.outputs.apple_deliver_polar }}",
        )
        plan_step = next(s for s in self.jobs["plan"]["steps"] if s.get("id") == "apple_signing_plan")
        self.assertIn("apple_deliver_polar=false", plan_step["run"])

        # Obsolete Required checks Polar marker step is removed; verify step forwards ios_attempt.
        required = self.jobs["required"]
        step_names = [s.get("name") for s in required["steps"]]
        self.assertNotIn("Authorize verified Polar build", step_names)
        verify_env = next(s for s in required["steps"] if s.get("name") == "Verify every stage")["env"]
        self.assertEqual(
            verify_env["APPLE_SIGNING_IOS_ATTEMPT"],
            "${{ needs.apple-signing-inputs.outputs.ios_attempt }}",
        )

        # No new iOS workflow added; apple_deliver_polar triggers apple-signing-inputs with ios input.
        self.assertEqual(
            sorted(p.name for p in WORKFLOWS.glob("*ios*.yml")),
            ["conn-ios-checks.yml"],
        )
        self.assertIn("needs.plan.outputs.apple_deliver_polar == 'true'", self.jobs["apple-signing-inputs"]["if"])
        self.assertEqual(
            self.jobs["apple-signing-inputs"]["with"]["ios"],
            "${{ needs.plan.outputs.apple_deliver_polar == 'true' }}",
        )

    def test_chromium_runtime_authorization_marker_in_required_checks(self):
        """Pinned Chromium runtime gets only a conditional positive marker step named
        'Authorize pinned Chromium runtime' in Required checks strictly after Verify every stage,
        parallel to Polar, driven solely by exact CEF pin changes in chromium-pin.json on green
        canonical protected main pushes, with no per-build Chromium signing/upload."""
        import apple_signing_plan as asp

        self.assertEqual(
            self.jobs["plan"]["outputs"]["apple_deliver_chromium"],
            "${{ steps.apple_signing_plan.outputs.apple_deliver_chromium }}",
        )
        plan_step = next(s for s in self.jobs["plan"]["steps"] if s.get("id") == "apple_signing_plan")
        self.assertIn("apple_deliver_chromium=false", plan_step["run"])

        required = self.jobs["required"]
        self.assertEqual(required["name"], asp.CHROMIUM_AUTHORIZE_JOB_NAME)
        step_names = [s.get("name") for s in required["steps"]]
        self.assertIn("Verify every stage", step_names)
        self.assertIn(asp.CHROMIUM_AUTHORIZE_STEP_NAME, step_names)
        self.assertGreater(
            step_names.index(asp.CHROMIUM_AUTHORIZE_STEP_NAME),
            step_names.index("Verify every stage"),
        )
        verify_env = next(s for s in required["steps"] if s.get("name") == "Verify every stage")["env"]
        self.assertEqual(
            verify_env["APPLE_DELIVER_CHROMIUM"],
            "${{ needs.plan.outputs.apple_deliver_chromium }}",
        )
        marker = next(s for s in required["steps"] if s.get("name") == asp.CHROMIUM_AUTHORIZE_STEP_NAME)
        cond = marker["if"]
        self.assertIn("success()", cond)
        self.assertNotIn("always()", cond)
        self.assertNotIn("uses", marker)
        for forbidden in ("codesign", "xcrun", "xcodebuild", "gh ", "curl", "builds-main"):
            self.assertNotIn(forbidden, marker["run"])

        def eval_marker(ctx, prior_steps_ok=True):
            expr = cond.replace("success()", "('1' == '1')" if prior_steps_ok else "('1' == '0')")
            return bool(eval_github_expression(expr, ctx))

        good = {
            "github.event_name": "push",
            "github.ref": "refs/heads/main",
            "github.repository": "hardimpactdev/orbit",
            "github.run_attempt": "2",
            "needs.plan.result": "success",
            "needs.verdict.result": "success",
            "needs.plan.outputs.run_attempt": "2",
            "needs.verdict.outputs.run_attempt": "2",
            "needs.plan.outputs.apple_deliver_chromium": "true",
        }
        self.assertTrue(eval_marker(good, prior_steps_ok=True))
        for label, prior_ok, override in (
            ("Verify every stage failed", False, {}),
            ("partial rerun plan from attempt 1", True, {"needs.plan.outputs.run_attempt": "1"}),
            ("partial rerun verdict from attempt 1", True, {"needs.verdict.outputs.run_attempt": "1"}),
            ("apple_deliver_chromium false", True, {"needs.plan.outputs.apple_deliver_chromium": "false"}),
            ("apple_deliver_chromium empty", True, {"needs.plan.outputs.apple_deliver_chromium": ""}),
            ("plan failed", True, {"needs.plan.result": "failure"}),
            ("verdict failed", True, {"needs.verdict.result": "failure"}),
            ("PR", True, {"github.event_name": "pull_request"}),
            ("merge_group", True, {"github.event_name": "merge_group", "github.ref": "refs/heads/gh-readonly-queue/main/pr-1"}),
            ("workflow_dispatch", True, {"github.event_name": "workflow_dispatch"}),
            ("feature branch", True, {"github.ref": "refs/heads/feature"}),
            ("tag push", True, {"github.ref": "refs/tags/cef-156.0.26-g8ea0c73"}),
            ("fork repo", True, {"github.repository": "fork/orbit"}),
        ):
            with self.subTest(label):
                self.assertFalse(eval_marker(good | override, prior_steps_ok=prior_ok), label)

        self.assertNotIn("apple_deliver_chromium", self.jobs["apple-signing-inputs"]["if"])
        self.assertNotIn("apple_deliver_chromium", self.jobs["publish"]["if"])

    def test_gpui_ci_runs_chromium_python_suites_and_bundle_app_offline_without_official_flag(self):
        """GPUI CI runs both Chromium Python test suites and test-bundle-app.sh offline on Linux
        whenever GPUI scripts or GPUI macOS checks run, and never sets CONN_WEB_OFFICIAL_RELEASE
        (which is restricted to official unsigned release builds in apple-signing-inputs.yml and
        bundle-app.sh --unsigned-release)."""
        gpui_wf = load("conn-gpui-checks.yml")
        gpui_text = (WORKFLOWS / "conn-gpui-checks.yml").read_text()
        self.assertNotIn("CONN_WEB_OFFICIAL_RELEASE", gpui_text)
        self.assertIn("scripts", gpui_wf["on"]["workflow_call"]["inputs"])
        self.assertEqual(
            self.jobs["plan"]["outputs"]["conn_mac_scripts"],
            "${{ steps.plan.outputs.conn_mac_scripts }}",
        )
        self.assertEqual(
            self.jobs["conn-gpui"]["with"]["scripts"],
            "${{ needs.plan.outputs.conn_mac_scripts == 'true' }}",
        )

        scripts_job = gpui_wf["jobs"]["scripts"]
        self.assertEqual(scripts_job["runs-on"], "ubuntu-24.04")
        self.assertEqual(
            scripts_job["if"],
            "github.event_name == 'workflow_dispatch' || inputs.scripts || inputs.macos",
        )
        steps = {s.get("name"): s for s in scripts_job["steps"]}
        self.assertIn("Chromium runtime and Mini signing script tests", steps)
        py_run = steps["Chromium runtime and Mini signing script tests"]["run"]
        self.assertIn("python3 -I -m unittest discover -s conn/apps/gpui/scripts -p 'test_chromium_runtime.py'", py_run)
        self.assertIn("python3 -I -m unittest discover -s conn/apps/gpui/scripts -p 'test_mini_sign_chromium_runtime.py'", py_run)
        self.assertIn("Bundle assembly script tests", steps)
        self.assertIn("conn/apps/gpui/scripts/test-bundle-app.sh", steps["Bundle assembly script tests"]["run"])
        self.assertIn("scripts", gpui_wf["jobs"]["checks"]["needs"])
        checks_env = gpui_wf["jobs"]["checks"]["steps"][0]["env"]
        self.assertEqual(checks_env["SCRIPTS"], "${{ needs.scripts.result }}")
        self.assertEqual(
            checks_env["WANT_SCRIPTS"],
            "${{ github.event_name == 'workflow_dispatch' || inputs.scripts || inputs.macos }}",
        )

        # Official unsigned release build in apple-signing-inputs.yml sets CONN_WEB_OFFICIAL_RELEASE=1.
        asi_wf = load("apple-signing-inputs.yml")
        build_step = next(
            s for s in asi_wf["jobs"]["build-conn"]["steps"]
            if s.get("name") == "Build release conn-app"
        )
        self.assertEqual((build_step.get("env") or {}).get("CONN_WEB_OFFICIAL_RELEASE"), "1")

    def test_conn_mac_eligible_pinned_vs_unpinned_bootstrap_admission_contract(self):
        """verify-conn unambiguously distinguishes eligible pinned Conn builds from
        unpinned-bootstrap builds at Hub admission without changing job names or artifact format:
        only cef_pin_status == 'pinned' runs Authorize/Upload/Confirm, while unpinned-bootstrap
        skips upload/authorization and runs Record unpinned Conn bootstrap readiness."""
        import apple_signing_plan as asp

        wf = load("apple-signing-inputs.yml")
        verify_steps = wf["jobs"]["verify-conn"]["steps"]
        by_name = {s.get("name"): s for s in verify_steps}
        names = [s.get("name") for s in verify_steps]

        verify_idx = names.index("Verify Conn provenance and bundle")
        auth_idx = names.index(asp.CONN_AUTHORIZE_STEP_NAME)
        upload_idx = names.index("Upload verified Conn signing input")
        confirm_idx = names.index("Confirm verified Conn artifact record")
        unpinned_idx = names.index(asp.CONN_UNPINNED_BOOTSTRAP_STEP_NAME)
        self.assertLess(verify_idx, auth_idx)
        self.assertLess(auth_idx, upload_idx)
        self.assertLess(upload_idx, confirm_idx)
        self.assertLess(confirm_idx, unpinned_idx)

        auth_step = by_name[asp.CONN_AUTHORIZE_STEP_NAME]
        upload_step = by_name["Upload verified Conn signing input"]
        confirm_step = by_name["Confirm verified Conn artifact record"]
        unpinned_step = by_name[asp.CONN_UNPINNED_BOOTSTRAP_STEP_NAME]

        # Positive authorization step does no signing, upload, or network I/O.
        self.assertNotIn("uses", auth_step)
        for forbidden in ("codesign", "xcrun", "xcodebuild", "gh ", "curl"):
            self.assertNotIn(forbidden, auth_step["run"])

        # Truthful messaging: verified eligible pinned input with eligible-only Hub automatic signing enabled.
        self.assertNotIn("Signing Disabled / Gated on Chromium", confirm_step["run"])
        self.assertNotIn("Hub signing activation remains gated", confirm_step["run"])
        self.assertIn("verified eligible pinned signing input", confirm_step["run"])
        self.assertIn("eligible for Hub automatic signing", confirm_step["run"])
        self.assertIn("never eligible for Hub signing", unpinned_step["run"])
        workflow_text = (ROOT / ".github/workflows/apple-signing-inputs.yml").read_text(encoding="utf-8")
        self.assertNotIn("apple-signing-activation", workflow_text)
        self.assertNotIn("Hub admission prepared", workflow_text)

        # Evaluate exact step `if:` conditions across pinned, unpinned-bootstrap, empty, and bogus states.
        for status, expect_pinned, expect_unpinned in (
            ("pinned", True, False),
            ("unpinned-bootstrap", False, True),
            ("", False, False),
            ("bogus", False, False),
        ):
            ctx = {"steps.verify.outputs.cef_pin_status": status}
            with self.subTest(cef_pin_status=status):
                for step in (auth_step, upload_step, confirm_step):
                    self.assertEqual(
                        bool(eval_github_expression(step["if"], ctx)),
                        expect_pinned,
                        (step["name"], status),
                    )
                self.assertEqual(
                    bool(eval_github_expression(unpinned_step["if"], ctx)),
                    expect_unpinned,
                    (unpinned_step["name"], status),
                )

    def test_rerun_same_attempt_guards_and_full_rerun_artifact_immutability(self):
        """Partial reruns fail closed with explicit actionable output ('Re-run all jobs') across
        publish, attest-*, and verify-*, while full reruns succeed cleanly using immutable
        per-attempt release-* and apple-signing-* artifact names without changing publication semantics."""
        import hashlib
        import io
        import json
        import tarfile
        import zipfile
        from unittest import mock

        wf = load("apple-signing-inputs.yml")

        # 1. Immutable per-attempt release-* artifact names avoid 409 Conflict on full rerun
        #    without ever using overwrite: true, and publish downloads only the current attempt.
        bin_upload = next(
            s for s in self.jobs["release-binaries"]["steps"]
            if str(s.get("uses", "")).startswith("actions/upload-artifact@")
        )
        arm64_upload = next(
            s for s in self.jobs["release-agent-linux-aarch64"]["steps"]
            if str(s.get("uses", "")).startswith("actions/upload-artifact@")
        )
        darwin_upload = next(
            s for s in self.jobs["release-agent-darwin"]["steps"]
            if str(s.get("uses", "")).startswith("actions/upload-artifact@")
        )
        pub_download = next(
            s for s in self.jobs["publish"]["steps"]
            if str(s.get("uses", "")).startswith("actions/download-artifact@")
        )
        self.assertEqual(bin_upload["with"]["name"], "release-linux-attempt-${{ github.run_attempt }}")
        self.assertNotIn("overwrite", bin_upload["with"])
        self.assertEqual(arm64_upload["with"]["name"], "release-orbit-agent-linux-aarch64-attempt-${{ github.run_attempt }}")
        self.assertNotIn("overwrite", arm64_upload["with"])
        self.assertEqual(darwin_upload["with"]["name"], "release-orbit-agent-darwin-arm64-attempt-${{ github.run_attempt }}")
        self.assertNotIn("overwrite", darwin_upload["with"])
        self.assertEqual(pub_download["with"]["pattern"], "release-*-attempt-${{ github.run_attempt }}")

        for job_key in ("attest-agent", "verify-agent"):
            dl = next(
                s for s in wf["jobs"][job_key]["steps"]
                if str(s.get("uses", "")).startswith("actions/download-artifact@")
            )
            self.assertEqual(dl["with"]["name"], "release-orbit-agent-darwin-arm64-attempt-${{ github.run_attempt }}", job_key)

        # Reusable workflow exports per-target attempts and accepts agent_build_attempt.
        self.assertIn("agent_build_attempt", wf["on"]["workflow_call"]["inputs"])
        self.assertEqual(
            self.jobs["apple-signing-inputs"]["with"]["agent_build_attempt"],
            "${{ needs.release-agent-darwin.outputs.run_attempt || '' }}",
        )
        self.assertEqual(
            set(wf["on"]["workflow_call"]["outputs"]),
            {"conn_server_attempt", "agent_attempt", "conn_attempt", "orbit_attempt", "remote_control_attempt", "ios_attempt",
             *(f"{target}_{key}" for target in ("conn_server", "agent", "conn", "orbit", "remote_control", "ios")
               for key in ("sha256", "artifact_id")), "conn_cef_pin_status"},
        )

        # 2. Execute the real "Require same run attempt" step scripts across publish, attest-*, verify-*.
        pub_guard = next(
            s["run"] for s in self.jobs["publish"]["steps"]
            if s.get("name") == "Require same run attempt for release artifacts"
        )
        with tempfile.TemporaryDirectory() as tmp:
            summary = Path(tmp) / "summary.md"
            base_env = {"PATH": "/usr/bin:/bin", "GITHUB_STEP_SUMMARY": str(summary)}
            # Full rerun attempt 2 passes (hub-only and agent).
            for env_extra in (
                {"GITHUB_RUN_ATTEMPT": "2", "BINARIES_ATTEMPT": "2", "LINUX_ARM64_ATTEMPT": "", "DARWIN_ATTEMPT": "", "AGENT_CHANGED": "false"},
                {"GITHUB_RUN_ATTEMPT": "2", "BINARIES_ATTEMPT": "2", "LINUX_ARM64_ATTEMPT": "2", "DARWIN_ATTEMPT": "2", "AGENT_CHANGED": "true"},
            ):
                p = subprocess.run(["bash", "-c", pub_guard], env=base_env | env_extra, capture_output=True, text=True)
                self.assertEqual(p.returncode, 0, (env_extra, p.stdout, p.stderr))
            # Partial rerun fails closed with actionable message.
            for env_extra in (
                {"GITHUB_RUN_ATTEMPT": "2", "BINARIES_ATTEMPT": "1", "LINUX_ARM64_ATTEMPT": "", "DARWIN_ATTEMPT": "", "AGENT_CHANGED": "false"},
                {"GITHUB_RUN_ATTEMPT": "2", "BINARIES_ATTEMPT": "2", "LINUX_ARM64_ATTEMPT": "1", "DARWIN_ATTEMPT": "2", "AGENT_CHANGED": "true"},
                {"GITHUB_RUN_ATTEMPT": "2", "BINARIES_ATTEMPT": "2", "LINUX_ARM64_ATTEMPT": "2", "DARWIN_ATTEMPT": "1", "AGENT_CHANGED": "true"},
                {"GITHUB_RUN_ATTEMPT": "2", "BINARIES_ATTEMPT": "", "LINUX_ARM64_ATTEMPT": "2", "DARWIN_ATTEMPT": "2", "AGENT_CHANGED": "true"},
            ):
                summary.write_text("")
                p = subprocess.run(["bash", "-c", pub_guard], env=base_env | env_extra, capture_output=True, text=True)
                self.assertEqual(p.returncode, 1, env_extra)
                self.assertIn("::error::", p.stdout)
                self.assertIn("Re-run all jobs", p.stdout)
                self.assertIn("Partial Workflow Rerun Refused", summary.read_text())

        for job_key in (
            "attest-conn-server", "verify-conn-server",
            "attest-agent", "verify-agent",
            "attest-conn", "verify-conn",
            "attest-orbit", "verify-orbit",
            "attest-remote-control", "verify-remote-control",
            "attest-ios", "verify-ios",
        ):
            steps = wf["jobs"][job_key]["steps"]
            self.assertEqual(steps[0]["name"], "Require same run attempt", job_key)
            guard = steps[0]["run"]
            is_verify = job_key.startswith("verify-")
            with tempfile.TemporaryDirectory() as tmp:
                gh_out = Path(tmp) / "out"
                summary = Path(tmp) / "summary.md"
                base_env = {
                    "PATH": "/usr/bin:/bin",
                    "GITHUB_OUTPUT": str(gh_out),
                    "GITHUB_STEP_SUMMARY": str(summary),
                }
                # Same attempt (1 or full rerun 2) succeeds and records run_attempt.
                for attempt in ("1", "2"):
                    gh_out.write_text("")
                    env = base_env | {"GITHUB_RUN_ATTEMPT": attempt, "BUILD_ATTEMPT": attempt}
                    if is_verify:
                        env["ATTEST_ATTEMPT"] = attempt
                    p = subprocess.run(["bash", "-c", guard], env=env, capture_output=True, text=True)
                    self.assertEqual(p.returncode, 0, (job_key, attempt, p.stdout, p.stderr))
                    self.assertIn(f"run_attempt={attempt}", gh_out.read_text())
                # Partial rerun (prior build or prior attest or missing) fails closed with actionable guidance.
                bad_cases = [{"GITHUB_RUN_ATTEMPT": "2", "BUILD_ATTEMPT": "1"}]
                if is_verify:
                    bad_cases[0]["ATTEST_ATTEMPT"] = "2"
                    bad_cases.append({"GITHUB_RUN_ATTEMPT": "2", "BUILD_ATTEMPT": "2", "ATTEST_ATTEMPT": "1"})
                    bad_cases.append({"GITHUB_RUN_ATTEMPT": "2", "BUILD_ATTEMPT": "1", "ATTEST_ATTEMPT": "1"})
                for bad_env in bad_cases:
                    summary.write_text("")
                    p = subprocess.run(["bash", "-c", guard], env=base_env | bad_env, capture_output=True, text=True)
                    self.assertEqual(p.returncode, 1, (job_key, bad_env))
                    self.assertIn("::error::", p.stdout)
                    self.assertIn("Re-run all jobs", p.stdout)
                    self.assertIn("Partial Workflow Rerun Refused", summary.read_text())

        # 3. Verify full rerun publishing succeeds cleanly with immutable per-attempt directories
        #    and already-published builds-main assets (preserving existing publication semantics).
        sha = "c" * 40
        with tempfile.TemporaryDirectory() as tmp:
            assets_dir = Path(tmp) / "assets"
            # Attempt 2 download pattern `release-*-attempt-2` yields only attempt-2 folders.
            linux_dir = assets_dir / "release-orbit-agent-attempt-2"
            arm64_dir = assets_dir / "release-orbit-agent-linux-aarch64-attempt-2"
            darwin_dir = assets_dir / "release-orbit-agent-darwin-arm64-attempt-2"
            linux_dir.mkdir(parents=True)
            arm64_dir.mkdir(parents=True)
            darwin_dir.mkdir(parents=True)

            def make_ustar_gz(payload):
                buf = io.BytesIO()
                with tarfile.open(fileobj=buf, mode="w:gz", format=tarfile.USTAR_FORMAT) as tf:
                    info = tarfile.TarInfo("orbit-agent")
                    info.size = len(payload)
                    tf.addfile(info, io.BytesIO(payload))
                return buf.getvalue()

            linux_name = f"orbit-agent-{sha}-linux-x86_64.tar.gz"
            arm64_name = f"orbit-agent-{sha}-linux-aarch64.tar.gz"
            darwin_name = f"orbit-agent-{sha}-darwin-arm64.zip"
            linux_bytes_a2 = make_ustar_gz(b"linux-attempt-2")
            arm64_bytes_a2 = make_ustar_gz(b"linux-arm64-attempt-2")
            darwin_buf = io.BytesIO()
            with zipfile.ZipFile(darwin_buf, "w") as zf:
                zf.writestr("Orbit Agent.app/Contents/MacOS/orbit-agent", b"darwin-attempt-2")
            darwin_bytes_a2 = darwin_buf.getvalue()
            (linux_dir / linux_name).write_bytes(linux_bytes_a2)
            (linux_dir / f"{linux_name}.sha256").write_text(
                f"{hashlib.sha256(linux_bytes_a2).hexdigest()}  {linux_name}\n"
            )
            (arm64_dir / arm64_name).write_bytes(arm64_bytes_a2)
            (arm64_dir / f"{arm64_name}.sha256").write_text(
                f"{hashlib.sha256(arm64_bytes_a2).hexdigest()}  {arm64_name}\n"
            )
            (darwin_dir / darwin_name).write_bytes(darwin_bytes_a2)
            (darwin_dir / f"{darwin_name}.sha256").write_text(
                f"{hashlib.sha256(darwin_bytes_a2).hexdigest()}  {darwin_name}\n"
            )

            # First publish validates all three attempt artifacts, and uploads both Linux architectures publicly.
            first_uploaded = []
            with (
                mock.patch.dict(os.environ, {"GITHUB_REPOSITORY": "hardimpactdev/orbit"}),
                mock.patch.object(github, "rolling_release", return_value=77),
                mock.patch.object(github, "assets", return_value=[]),
                mock.patch.object(github, "upload", side_effect=lambda *a, **k: first_uploaded.append(a[1].name)),
            ):
                github.publish(assets_dir, sha, ["orbit-agent"])
            self.assertCountEqual(
                first_uploaded,
                [linux_name, f"{linux_name}.sha256", arm64_name, f"{arm64_name}.sha256"],
            )

            # Simulate Attempt 1 already having published immutable Linux assets (and also with legacy Darwin).
            linux_a1_sha = hashlib.sha256(b"linux-attempt-1").hexdigest()
            arm64_a1_sha = hashlib.sha256(b"linux-arm64-attempt-1").hexdigest()
            darwin_a1_sha = hashlib.sha256(b"darwin-attempt-1").hexdigest()
            linux_a1_csum = f"{linux_a1_sha}  {linux_name}\n".encode()
            arm64_a1_csum = f"{arm64_a1_sha}  {arm64_name}\n".encode()
            darwin_a1_csum = f"{darwin_a1_sha}  {darwin_name}\n".encode()
            linux_existing = [
                {"id": 1, "name": linux_name, "state": "uploaded", "digest": f"sha256:{linux_a1_sha}", "created_at": "2026-12-15T00:00:00Z"},
                {"id": 2, "name": f"{linux_name}.sha256", "state": "uploaded", "digest": f"sha256:{hashlib.sha256(linux_a1_csum).hexdigest()}", "created_at": "2026-12-15T00:00:00Z"},
                {"id": 5, "name": arm64_name, "state": "uploaded", "digest": f"sha256:{arm64_a1_sha}", "created_at": "2026-12-15T00:00:00Z"},
                {"id": 6, "name": f"{arm64_name}.sha256", "state": "uploaded", "digest": f"sha256:{hashlib.sha256(arm64_a1_csum).hexdigest()}", "created_at": "2026-12-15T00:00:00Z"},
            ]
            legacy_existing = linux_existing + [
                {"id": 3, "name": darwin_name, "state": "uploaded", "digest": f"sha256:{darwin_a1_sha}", "created_at": "2026-12-15T00:00:00Z"},
                {"id": 4, "name": f"{darwin_name}.sha256", "state": "uploaded", "digest": f"sha256:{hashlib.sha256(darwin_a1_csum).hexdigest()}", "created_at": "2026-12-15T00:00:00Z"},
            ]
            for existing in (linux_existing, legacy_existing):
                uploaded = []
                (linux_dir / f"{linux_name}.sha256").write_text(
                    f"{hashlib.sha256(linux_bytes_a2).hexdigest()}  {linux_name}\n"
                )
                (arm64_dir / f"{arm64_name}.sha256").write_text(
                    f"{hashlib.sha256(arm64_bytes_a2).hexdigest()}  {arm64_name}\n"
                )
                with (
                    mock.patch.dict(os.environ, {"GITHUB_REPOSITORY": "hardimpactdev/orbit"}),
                    mock.patch.object(github, "rolling_release", return_value=77),
                    mock.patch.object(github, "assets", return_value=existing),
                    mock.patch.object(github, "upload", side_effect=lambda *a, **k: uploaded.append(a)),
                    mock.patch.object(github, "gh") as gh_mock,
                ):
                    github.publish(assets_dir, sha, ["orbit-agent"])
                # Already-published Attempt 1 assets stay immutable; full rerun succeeds with zero overwrites or deletions.
                self.assertEqual(uploaded, [])
                gh_mock.assert_not_called()

            # Negative control: if attempt-1 and attempt-2 were mixed (broken pattern), publish refuses.
            dup_dir = assets_dir / "release-orbit-agent-attempt-1"
            dup_dir.mkdir()
            (dup_dir / linux_name).write_bytes(linux_bytes_a2)
            (dup_dir / f"{linux_name}.sha256").write_text(
                f"{hashlib.sha256(linux_bytes_a2).hexdigest()}  {linux_name}\n"
            )
            with (
                mock.patch.dict(os.environ, {"GITHUB_REPOSITORY": "hardimpactdev/orbit"}),
                self.assertRaises(ValueError),
            ):
                github.publish(assets_dir, sha, ["orbit-agent"])

    def test_apple_signing_verify_scripts_offline_positive_and_negative(self):
        """Execute the real inline verification and artifact-confirmation scripts from
        apple-signing-inputs.yml offline with stubbed `gh` and synthetic artifacts, covering
        positive flows and tampering/mismatch negatives for Conn Server, Orbit Agent, and Conn."""
        import hashlib
        import io
        import json
        import plistlib
        import tarfile
        from textwrap import dedent
        import zipfile

        wf = load("apple-signing-inputs.yml")
        sha = "a" * 40
        run_id = "987654321"
        run_attempt = "2"

        def make_attestation(filename, digest, **overrides):
            cert = {
                "sourceRepositoryURI": "https://github.com/hardimpactdev/orbit",
                "sourceRepositoryRef": "refs/heads/main",
                "sourceRepositoryDigest": sha,
                "runnerEnvironment": "github-hosted",
                "buildSignerURI": "https://github.com/hardimpactdev/orbit/.github/workflows/apple-signing-inputs.yml@refs/heads/main",
                "buildConfigURI": "https://github.com/hardimpactdev/orbit/.github/workflows/ci.yml@refs/heads/main",
                "runInvocationURI": f"https://github.com/hardimpactdev/orbit/actions/runs/{run_id}/attempts/{run_attempt}",
            }
            workflow = {
                "repository": "https://github.com/hardimpactdev/orbit",
                "path": ".github/workflows/ci.yml",
                "ref": "refs/heads/main",
            }
            subject = [{"name": filename, "digest": {"sha256": digest}}]
            for key, value in overrides.items():
                if key in cert:
                    cert[key] = value
                elif key.startswith("wf_"):
                    workflow[key.removeprefix("wf_")] = value
                elif key == "subject_digest":
                    subject[0]["digest"]["sha256"] = value
                elif key == "subject_name":
                    subject[0]["name"] = value
            return [{
                "verificationResult": {
                    "signature": {"certificate": cert},
                    "statement": {
                        "subject": subject,
                        "predicate": {"buildDefinition": {"externalParameters": {"workflow": workflow}}},
                    },
                }
            }]

        def write_gh_stub(bin_dir, fixtures_dir):
            stub = bin_dir / "gh"
            stub.write_text(
                "#!/usr/bin/env bash\n"
                "set -euo pipefail\n"
                f'FIXTURES="{fixtures_dir}"\n'
                'if [[ "$1" == "attestation" && "$2" == "verify" ]]; then\n'
                '  file="${3##*/}"\n'
                '  cat "$FIXTURES/att-$file.json"\n'
                'elif [[ "$1" == "api" ]]; then\n'
                '  if [[ "$*" == *"/actions/runs/"*"/artifacts"* ]]; then\n'
                '    cat "$FIXTURES/run-artifacts.json"\n'
                '  else\n'
                '    cat "$FIXTURES/artifact.json"\n'
                '  fi\n'
                'else\n'
                '  echo "unexpected gh invocation: $*" >&2; exit 99\n'
                'fi\n'
            )
            stub.chmod(0o755)

        def sha256_bytes(data):
            return hashlib.sha256(data).hexdigest()

        remote_steps = wf["jobs"]["verify-remote-control"]["steps"]
        remote_verify = next(s["run"] for s in remote_steps if s.get("id") == "verify")
        remote_confirm = next(s["run"] for s in remote_steps if s.get("id") == "confirm_artifact")
        remote_name = "orbit-remote-control-0.1.0-macos-arm64-unsigned.zip"
        for mismatch in (None, "CFBundleIdentifier", "CFBundleExecutable", "ProgramArguments", "digest"):
            with self.subTest(remote=mismatch), tempfile.TemporaryDirectory() as tmp:
                work = Path(tmp)
                (work / "verified").mkdir()
                write_gh_stub(work, work)
                archive = work / "verified" / remote_name
                app = "Orbit Remote Control.app/Contents"
                with zipfile.ZipFile(archive, "w") as zf:
                    for nested in (False, True):
                        folder = f"{app}/Helpers/Orbit Remote Control Helper.app/Contents" if nested else app
                        identifier = "dev.hardimpact.orbit.remote-control" + (".helper" if nested else "")
                        exe = "orbit-remote-control" + ("-helper" if nested else "")
                        info = {"CFBundleIdentifier": identifier, "CFBundleExecutable": exe,
                                "CFBundlePackageType": "APPL", "CFBundleShortVersionString": "0.1.0",
                                "CFBundleVersion": "0.1.0"}
                        resources = ROOT / "apps/remote-control" / ("macos/Resources" if nested else "resources")
                        agent = plistlib.loads((resources / f"{identifier}.plist").read_bytes())
                        if nested and mismatch in info:
                            info[mismatch] = "OrbitRemoteControlHelper"
                        if nested and mismatch == "ProgramArguments":
                            agent[mismatch] = ["__EXECUTABLE_PATH__", "serve"]
                        for path, data, mode in (("Info.plist", plistlib.dumps(info), 0o100644),
                                                 (f"Resources/{identifier}.plist", plistlib.dumps(agent), 0o100644),
                                                 (f"MacOS/{exe}", b"binary", 0o100755)):
                            entry = zipfile.ZipInfo(f"{folder}/{path}")
                            entry.external_attr = mode << 16
                            zf.writestr(entry, data)
                digest = "0" * 64 if mismatch == "digest" else sha256_bytes(archive.read_bytes())
                (work / f"att-{remote_name}.json").write_text(json.dumps(make_attestation(remote_name, digest)))
                env = {"PATH": f"{tmp}:/usr/bin:/bin:/sbin", "RUNNER_TEMP": tmp, "GITHUB_SHA": sha,
                       "GITHUB_RUN_ID": run_id, "GITHUB_RUN_ATTEMPT": run_attempt, "VERSION": "0.1.0",
                       "GITHUB_OUTPUT": str(work / "out"), "GH_TOKEN": "synthetic-token"}
                result = subprocess.run(["bash", "-c", remote_verify], cwd=work, env=env,
                                        capture_output=True, text=True)
                self.assertNotIn(env["GH_TOKEN"], result.stdout + result.stderr)
                self.assertEqual(result.returncode == 0, mismatch is None, result.stderr)
                if mismatch is None:
                    self.assertIn(f"zip_sha256={digest}", (work / "out").read_text())

        # ---- 1. Conn Server verify + confirm ----
        conn_server_verify = next(
            s["run"] for s in wf["jobs"]["verify-conn-server"]["steps"]
            if s.get("name") == "Verify Conn Server provenance and manifest"
        )
        conn_server_confirm = next(
            s["run"] for s in wf["jobs"]["verify-conn-server"]["steps"]
            if s.get("name") == "Confirm verified Conn Server artifact record"
        )

        def run_conn_server(mutate=None):
            with tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                work = tmp_path / "work"
                verified = work / "verified"
                verified.mkdir(parents=True)
                runner_temp = tmp_path / "temp"
                runner_temp.mkdir()
                fixtures = tmp_path / "fixtures"
                fixtures.mkdir()
                bin_dir = tmp_path / "bin"
                bin_dir.mkdir()
                write_gh_stub(bin_dir, fixtures)

                version = "0.7.7"
                zip_name = f"conn-server-{version}-macos-arm64-unsigned.zip"
                manifest_name = f"conn-server-{version}-macos-arm64-unsigned.json"
                plist_bytes = plistlib.dumps({
                    "CFBundleIdentifier": "dev.hardimpact.conn.server",
                    "CFBundleShortVersionString": version,
                    "ConnServerCommit": sha,
                })
                buf = io.BytesIO()
                with zipfile.ZipFile(buf, "w") as zf:
                    zf.writestr("Conn Server.app/Contents/Info.plist", plist_bytes)
                    zf.writestr("Conn Server.app/Contents/MacOS/conn-server", b"macho")
                    if mutate == "codesig":
                        zf.writestr("Conn Server.app/Contents/_CodeSignature/CodeResources", b"sig")
                zip_bytes = buf.getvalue()
                (verified / zip_name).write_bytes(zip_bytes)
                zip_sha = sha256_bytes(zip_bytes)

                manifest = {
                    "schema": 1,
                    "kind": "conn-server-macos-arm64-unsigned",
                    "version": version,
                    "tag": "conn-server-v0.7.7" if mutate == "non_null_tag" else None,
                    "commit": sha,
                    "repository": "hardimpactdev/orbit",
                    "run": {"id": run_id, "attempt": "1" if mutate == "wrong_manifest_attempt" else run_attempt},
                    "zip": {"name": zip_name, "sha256": zip_sha, "bytes": len(zip_bytes)},
                    "entries": [],
                }
                manifest_bytes = json.dumps(manifest).encode()
                (verified / manifest_name).write_bytes(manifest_bytes)
                manifest_sha = sha256_bytes(manifest_bytes)

                att_overrides = {}
                if mutate == "self_hosted":
                    att_overrides["runnerEnvironment"] = "self-hosted"
                elif mutate == "wrong_attempt":
                    att_overrides["runInvocationURI"] = f"https://github.com/hardimpactdev/orbit/actions/runs/{run_id}/attempts/1"
                elif mutate == "wrong_caller":
                    att_overrides["buildConfigURI"] = "https://github.com/hardimpactdev/orbit/.github/workflows/other.yml@refs/heads/main"
                elif mutate == "wrong_ref":
                    att_overrides["sourceRepositoryRef"] = "refs/heads/feature"
                elif mutate == "bad_digest":
                    att_overrides["subject_digest"] = "0" * 64
                if mutate == "extra_file":
                    (verified / "extra.txt").write_text("nope")

                (fixtures / f"att-{zip_name}.json").write_text(json.dumps(make_attestation(zip_name, zip_sha, **att_overrides)))
                (fixtures / f"att-{manifest_name}.json").write_text(json.dumps(make_attestation(manifest_name, manifest_sha)))

                gh_out = tmp_path / "github_output"
                gh_out.write_text("")
                env = {
                    # /sbin holds macOS's sha256sum.
                    "PATH": f"{bin_dir}:/usr/bin:/bin:/sbin",
                    "GITHUB_SHA": sha,
                    "GITHUB_RUN_ID": run_id,
                    "GITHUB_RUN_ATTEMPT": run_attempt,
                    "GITHUB_OUTPUT": str(gh_out),
                    "RUNNER_TEMP": str(runner_temp),
                    "VERSION": version,
                    "GH_TOKEN": "stub",
                }
                proc = subprocess.run(["bash", "-c", conn_server_verify], cwd=work, env=env, capture_output=True, text=True)
                return proc, gh_out.read_text()

        proc, out = run_conn_server()
        self.assertEqual(proc.returncode, 0, (proc.stdout, proc.stderr))
        self.assertIn("zip_sha256=", out)
        for bad in ("codesig", "non_null_tag", "wrong_manifest_attempt", "self_hosted",
                    "wrong_attempt", "wrong_caller", "wrong_ref", "bad_digest", "extra_file"):
            with self.subTest(conn_server_negative=bad):
                proc, _ = run_conn_server(bad)
                self.assertNotEqual(proc.returncode, 0, bad)

        # ---- 2. Orbit Agent verify ----
        tech_verify = next(
            s["run"] for s in wf["jobs"]["verify-agent"]["steps"]
            if s.get("name") == "Verify Orbit Agent provenance and archive"
        )

        def run_agent(mutate=None):
            with tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                work = tmp_path / "work"
                stage = work / "stage"
                stage.mkdir(parents=True)
                runner_temp = tmp_path / "temp"
                runner_temp.mkdir()
                fixtures = tmp_path / "fixtures"
                fixtures.mkdir()
                bin_dir = tmp_path / "bin"
                bin_dir.mkdir()
                write_gh_stub(bin_dir, fixtures)

                archive_name = f"orbit-agent-{sha}-darwin-arm64.zip"
                plist_obj = {
                    "CFBundleIdentifier": "com.example.orbit-agent" if mutate == "retired_bundle_id" else "dev.hardimpact.orbit.agent",
                    "CFBundleName": "Orbit Agent",
                    "CFBundleDisplayName": "Orbit Agent",
                    "CFBundleExecutable": "orbit-agent",
                    "CFBundlePackageType": "APPL",
                    "CFBundleIconFile": "Orbit",
                    "CFBundleShortVersionString": "0.1.0",
                    "CFBundleVersion": "0.1.0",
                    "OrbitAgentCommit": "0" * 40 if mutate == "wrong_commit" else sha,
                    "LSUIElement": True,
                }
                if mutate == "disallowed_orbit_key":
                    plist_obj["OrbitExtraKey"] = "nope"
                plist_bytes = plistlib.dumps(plist_obj)
                buf = io.BytesIO()
                with zipfile.ZipFile(buf, "w") as zf:
                    zf.writestr("Orbit Agent.app/Contents/Info.plist", plist_bytes)
                    zf.writestr("Orbit Agent.app/Contents/MacOS/orbit-agent", b"macho-agent")
                    if mutate != "missing_icon":
                        zf.writestr(
                            "Orbit Agent.app/Contents/Resources/Orbit.icns",
                            b"BAD!" if mutate == "bad_icon" else b"icns\x00\x00\x00\x08",
                        )
                    if mutate == "extra_helper":
                        zf.writestr("Orbit Agent.app/Contents/MacOS/helper", b"rogue")
                    if mutate == "codesig":
                        zf.writestr("Orbit Agent.app/Contents/_CodeSignature/CodeResources", b"sig")
                    if mutate == "case_collision":
                        zf.writestr("Orbit Agent.app/Contents/Resources/orbit.icns", b"icns\x00\x00\x00\x08")
                    if mutate == "symlink":
                        sym = zipfile.ZipInfo("Orbit Agent.app/Contents/Resources/link")
                        sym.external_attr = (0o120777 << 16)
                        zf.writestr(sym, "Orbit.icns")
                archive_bytes = buf.getvalue()
                (stage / archive_name).write_bytes(archive_bytes)
                archive_sha = sha256_bytes(archive_bytes)
                (stage / f"{archive_name}.sha256").write_text(
                    f"{'0' * 64 if mutate == 'bad_sha256_file' else archive_sha}  {archive_name}\n"
                )
                att_overrides = {"wf_path": ".github/workflows/other.yml"} if mutate == "wrong_slsa_workflow" else {}
                (fixtures / f"att-{archive_name}.json").write_text(
                    json.dumps(make_attestation(archive_name, archive_sha, **att_overrides))
                )
                gh_out = tmp_path / "github_output"
                gh_out.write_text("")
                env = {
                    "PATH": f"{bin_dir}:/usr/bin:/bin:/sbin",
                    "GITHUB_SHA": sha,
                    "GITHUB_RUN_ID": run_id,
                    "GITHUB_RUN_ATTEMPT": run_attempt,
                    "GITHUB_OUTPUT": str(gh_out),
                    "RUNNER_TEMP": str(runner_temp),
                    "GH_TOKEN": "stub",
                    # The producer digest release-agent-darwin reported for this attempt.
                    "BUILD_SHA256": {"other_producer_digest": "e" * 64, "no_producer_digest": ""}.get(
                        mutate, archive_sha),
                }
                proc = subprocess.run(["bash", "-c", tech_verify], cwd=work, env=env, capture_output=True, text=True)
                verified_files = sorted(p.name for p in (work / "verified").iterdir()) if (work / "verified").exists() else []
                return proc, verified_files

        proc, verified_files = run_agent()
        self.assertEqual(proc.returncode, 0, (proc.stdout, proc.stderr))
        self.assertEqual(verified_files, [f"orbit-agent-{sha}-darwin-arm64.zip"])
        for bad in (
            "retired_bundle_id",
            "extra_helper",
            "missing_icon",
            "bad_icon",
            "wrong_commit",
            "codesig",
            "case_collision",
            "symlink",
            "disallowed_orbit_key",
            "bad_sha256_file",
            "wrong_slsa_workflow",
            "other_producer_digest",
            "no_producer_digest",
        ):
            with self.subTest(agent_negative=bad):
                proc, _ = run_agent(bad)
                self.assertNotEqual(proc.returncode, 0, bad)

        # ---- 3. Conn verify ----
        cmd_verify = next(
            s["run"] for s in wf["jobs"]["verify-conn"]["steps"]
            if s.get("name") == "Verify Conn provenance and bundle"
        )

        sample_cef_version = "156.0.26+g8ea0c73+chromium-156.0.8078.88"
        sample_cef_tag = "cef-156.0.26-g8ea0c73"
        sample_cef_sha = "f" * 64
        sample_cef_bytes = 142345678
        sample_cef_url = f"https://github.com/hardimpactdev/orbit/releases/download/{sample_cef_tag}/conn-cef-macos-arm64.zip"

        def run_conn_mac(mutate=None, *, pin_status="pinned", layout="legacy", panel_service=False):
            with tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                work = tmp_path / "work"
                verified = work / "verified"
                verified.mkdir(parents=True)
                runner_temp = tmp_path / "temp"
                runner_temp.mkdir()
                fixtures = tmp_path / "fixtures"
                fixtures.mkdir()
                bin_dir = tmp_path / "bin"
                bin_dir.mkdir()
                write_gh_stub(bin_dir, fixtures)

                version = "0.1.0"
                zip_name = f"conn-gpui-{version}-macos-arm64-unsigned.zip"
                plist_obj = {
                    "CFBundleIdentifier": "com.example.conn" if mutate == "legacy_bundle_id" else "dev.hardimpact.conn",
                    "CFBundleName": "Conn Old" if mutate == "legacy_bundle_name" else "Conn",
                    "CFBundleDisplayName": "Conn Dev" if mutate == "dev_display_name" else "Conn",
                    "CFBundleShortVersionString": version,
                    "OrbitSourceCommit": sha,
                }
                if mutate == "missing_bundle_name":
                    del plist_obj["CFBundleName"]
                if pin_status == "pinned" and mutate != "pinned_missing_cef_keys":
                    plist_obj["OrbitCefVersion"] = sample_cef_version
                    plist_obj["OrbitCefArchiveSha256"] = "0" * 64 if mutate == "pinned_wrong_cef_sha" else sample_cef_sha
                    if mutate == "pinned_bytes_as_string":
                        plist_obj["OrbitCefArchiveBytes"] = str(sample_cef_bytes)
                    elif mutate == "pinned_bytes_below_min":
                        plist_obj["OrbitCefArchiveBytes"] = 139_999_999
                    else:
                        plist_obj["OrbitCefArchiveBytes"] = sample_cef_bytes
                    if mutate == "pinned_extra_cef_key":
                        plist_obj["OrbitCefExtra"] = "unexpected"
                elif pin_status == "unpinned-bootstrap" and mutate == "unpinned_stray_cef_key":
                    plist_obj["OrbitCefVersion"] = sample_cef_version
                elif pin_status == "unpinned-bootstrap" and mutate == "unpinned_extra_cef_key":
                    plist_obj["OrbitCefExtra"] = "unexpected"
                plist_bytes = plistlib.dumps(plist_obj)
                # CI emits only `Conn.app`; the identity before the rename is a rejection fixture.
                app = "Conn Old.app" if mutate == "legacy_app_root" else "Conn.app"
                buf = io.BytesIO()
                with zipfile.ZipFile(buf, "w") as zf:
                    zf.writestr(f"{app}/Contents/Info.plist", plist_bytes)
                    executable = "conn-app" if mutate == "legacy_executable" else "conn"
                    zf.writestr(f"{app}/Contents/MacOS/{executable}", b"app")
                    zf.writestr(f"{app}/Contents/MacOS/conn-browser-panel", b"browser")
                    # Flat CEF helpers belong to the legacy layout; the mixed fixture adds them
                    # next to a nested Conn CEF Host.app.
                    if layout == "legacy" or mutate == "nested_mixed_flat_cef":
                        if mutate != "missing_cef_helper":
                            zf.writestr(f"{app}/Contents/MacOS/conn-cef-helper", b"cef-bin")
                        if mutate != "missing_cef_renderer":
                            zf.writestr(
                                f"{app}/Contents/MacOS/conn-cef-renderer",
                                b"cef-different" if mutate == "mismatched_cef_bytes" else b"cef-bin",
                            )
                    if layout == "nested":
                        host = f"{app}/Contents/Helpers/Conn CEF Host.app"
                        if mutate != "nested_missing_host_plist":
                            host_id = {
                                "nested_wrong_bundle_id": "dev.hardimpact.conn",
                                "nested_legacy_bundle_id": "com.example.conn.cef-host",
                            }.get(mutate, "dev.hardimpact.conn.cef-host")
                            zf.writestr(
                                f"{host}/Contents/Info.plist",
                                plistlib.dumps({"CFBundleIdentifier": host_id}),
                            )
                        if mutate != "nested_missing_cef_host":
                            zf.writestr(
                                f"{host}/Contents/MacOS/conn-cef-host",
                                b"" if mutate == "nested_empty_cef_host" else b"cef-host",
                            )
                        if mutate != "nested_missing_cef_helper":
                            zf.writestr(
                                f"{host}/Contents/MacOS/conn-cef-helper",
                                b"" if mutate == "nested_empty_cef_helpers" else b"cef-bin",
                            )
                        if mutate != "nested_missing_cef_renderer":
                            nested_renderer = b"cef-bin"
                            if mutate == "nested_mismatched_cef_bytes":
                                nested_renderer = b"cef-different"
                            elif mutate == "nested_empty_cef_helpers":
                                nested_renderer = b""
                            zf.writestr(f"{host}/Contents/MacOS/conn-cef-renderer", nested_renderer)
                        if mutate == "nested_extra_host_bin":
                            zf.writestr(f"{host}/Contents/MacOS/rogue", b"rogue")
                        if mutate == "nested_codesig":
                            zf.writestr(f"{host}/Contents/_CodeSignature/CodeResources", b"sig")
                        if mutate == "panel_service_in_cef_host":
                            zf.writestr(f"{host}/Contents/MacOS/conn-panel-service", b"panel")
                    if mutate != "missing_helper":
                        zf.writestr(f"{app}/Contents/MacOS/conn-database-helper", b"db")
                    # Optional lazy panel session daemon, flat in Contents/MacOS in both layouts.
                    if panel_service or mutate == "empty_panel_service":
                        zf.writestr(
                            f"{app}/Contents/MacOS/conn-panel-service",
                            b"" if mutate == "empty_panel_service" else b"panel",
                        )
                    if mutate == "extra_macos_bin":
                        zf.writestr(f"{app}/Contents/MacOS/rogue", b"rogue")
                    if mutate == "misnamed_panel_service":
                        zf.writestr(f"{app}/Contents/MacOS/conn-panel-services", b"panel")
                    if mutate == "codesig":
                        zf.writestr(f"{app}/Contents/_CodeSignature/CodeResources", b"sig")
                    if mutate == "stray_top_level_entry":
                        zf.writestr("README.txt", b"stray")
                zip_bytes = buf.getvalue()
                (verified / zip_name).write_bytes(zip_bytes)
                zip_sha = sha256_bytes(zip_bytes)
                (fixtures / f"att-{zip_name}.json").write_text(json.dumps(make_attestation(zip_name, zip_sha)))
                gh_out = tmp_path / "github_output"
                gh_out.write_text("")
                env = {
                    "PATH": f"{bin_dir}:/usr/bin:/bin:/sbin",
                    "GITHUB_SHA": sha,
                    "GITHUB_RUN_ID": run_id,
                    "GITHUB_RUN_ATTEMPT": run_attempt,
                    "GITHUB_OUTPUT": str(gh_out),
                    "RUNNER_TEMP": str(runner_temp),
                    "VERSION": version,
                    "CEF_PIN_STATUS": "bogus" if mutate == "unknown_pin_status" else pin_status,
                    "CEF_RELEASE_TAG": (
                        "cef-999.0.0-gdeadbee" if mutate == "pinned_wrong_release_tag"
                        else ("" if mutate == "unpinned_empty_release_tag" else sample_cef_tag)
                    ),
                    "CEF_VERSION": sample_cef_version if pin_status == "pinned" else "",
                    "CEF_ARCHIVE_SHA256": sample_cef_sha if pin_status == "pinned" else "",
                    "CEF_ARCHIVE_BYTES": (
                        "139999999" if mutate == "pinned_bytes_below_min"
                        else (str(sample_cef_bytes) if pin_status == "pinned" else "")
                    ),
                    "GH_TOKEN": "stub",
                }
                proc = subprocess.run(["bash", "-c", cmd_verify], cwd=work, env=env, capture_output=True, text=True)
                return proc, gh_out.read_text()

        proc, out = run_conn_mac(pin_status="pinned")
        self.assertEqual(proc.returncode, 0, (proc.stdout, proc.stderr))
        self.assertIn("cef_pin_status=pinned", out)
        proc, out = run_conn_mac(pin_status="unpinned-bootstrap")
        self.assertEqual(proc.returncode, 0, (proc.stdout, proc.stderr))
        self.assertIn("cef_pin_status=unpinned-bootstrap", out)
        for bad, status in (
            ("missing_helper", "pinned"),
            ("missing_cef_helper", "pinned"),
            ("missing_cef_renderer", "pinned"),
            ("extra_macos_bin", "pinned"),
            ("mismatched_cef_bytes", "pinned"),
            ("codesig", "pinned"),
            ("pinned_missing_cef_keys", "pinned"),
            ("pinned_wrong_cef_sha", "pinned"),
            ("pinned_bytes_as_string", "pinned"),
            ("pinned_bytes_below_min", "pinned"),
            ("pinned_extra_cef_key", "pinned"),
            ("pinned_wrong_release_tag", "pinned"),
            ("unpinned_stray_cef_key", "unpinned-bootstrap"),
            ("unpinned_extra_cef_key", "unpinned-bootstrap"),
            ("unpinned_empty_release_tag", "unpinned-bootstrap"),
            ("unknown_pin_status", "pinned"),
            ("legacy_app_root", "pinned"),
            ("legacy_bundle_id", "pinned"),
            ("legacy_executable", "pinned"),
            ("stray_top_level_entry", "pinned"),
            ("legacy_bundle_name", "pinned"),
            ("dev_display_name", "pinned"),
            ("missing_bundle_name", "pinned"),
        ):
            with self.subTest(conn_mac_negative=bad):
                proc, _ = run_conn_mac(bad, pin_status=status)
                self.assertNotEqual(proc.returncode, 0, bad)

        # Nested CEF host layout: Contents/Helpers/Conn CEF Host.app holds the CEF
        # executables, while OrbitCef* stays on the outer Conn.app Info.plist.
        for status in ("pinned", "unpinned-bootstrap"):
            with self.subTest(conn_mac_nested_positive=status):
                proc, out = run_conn_mac(pin_status=status, layout="nested")
                self.assertEqual(proc.returncode, 0, (proc.stdout, proc.stderr))
                self.assertIn(f"cef_pin_status={status}", out)
        for bad, status in (
            ("nested_mixed_flat_cef", "pinned"),
            ("nested_wrong_bundle_id", "pinned"),
            ("nested_legacy_bundle_id", "pinned"),
            ("nested_missing_host_plist", "pinned"),
            ("nested_missing_cef_host", "pinned"),
            ("nested_empty_cef_host", "pinned"),
            ("nested_missing_cef_helper", "pinned"),
            ("nested_missing_cef_renderer", "pinned"),
            ("nested_mismatched_cef_bytes", "pinned"),
            ("nested_empty_cef_helpers", "pinned"),
            ("nested_extra_host_bin", "pinned"),
            ("nested_codesig", "pinned"),
            ("nested_codesig", "unpinned-bootstrap"),
            ("codesig", "pinned"),
            ("missing_helper", "pinned"),
            ("extra_macos_bin", "pinned"),
            ("pinned_missing_cef_keys", "pinned"),
            ("pinned_wrong_cef_sha", "pinned"),
            ("unpinned_stray_cef_key", "unpinned-bootstrap"),
        ):
            with self.subTest(conn_mac_nested_negative=bad, status=status):
                proc, _ = run_conn_mac(bad, pin_status=status, layout="nested")
                self.assertNotEqual(proc.returncode, 0, bad)

        # Optional conn-panel-service: accepted present (non-empty) or absent in both layouts,
        # while unknown executables, an empty daemon, mixed layouts and signatures still fail.
        for layout in ("legacy", "nested"):
            for status in ("pinned", "unpinned-bootstrap"):
                for panel_service in (False, True):
                    with self.subTest(
                        conn_mac_panel_service_positive=layout, status=status, present=panel_service
                    ):
                        proc, out = run_conn_mac(
                            pin_status=status, layout=layout, panel_service=panel_service
                        )
                        self.assertEqual(proc.returncode, 0, (proc.stdout, proc.stderr))
                        self.assertIn(f"cef_pin_status={status}", out)
            for bad, panel_service in (
                ("empty_panel_service", False),
                ("extra_macos_bin", True),
                ("misnamed_panel_service", False),
                ("misnamed_panel_service", True),
                ("missing_helper", True),
                ("codesig", True),
            ):
                with self.subTest(conn_mac_panel_service_negative=bad, layout=layout, present=panel_service):
                    proc, _ = run_conn_mac(bad, layout=layout, panel_service=panel_service)
                    self.assertNotEqual(proc.returncode, 0, (bad, layout))
        for bad in ("nested_mixed_flat_cef", "nested_codesig", "nested_extra_host_bin", "panel_service_in_cef_host"):
            for panel_service in (False, True):
                with self.subTest(conn_mac_panel_service_nested_negative=bad, present=panel_service):
                    proc, _ = run_conn_mac(bad, layout="nested", panel_service=panel_service)
                    self.assertNotEqual(proc.returncode, 0, bad)
        proc, _ = run_conn_mac("missing_cef_helper", layout="legacy", panel_service=True)
        self.assertNotEqual(proc.returncode, 0)
        proc, _ = run_conn_mac("empty_panel_service", layout="nested")
        self.assertIn("conn-panel-service must be non-empty", proc.stdout + proc.stderr)

        # ---- 3b. Conn pinned Chromium GitHub release metadata lookup (two-stage bootstrap) ----
        cef_lookup = next(
            s["run"] for s in wf["jobs"]["build-conn"]["steps"]
            if s.get("name") == "Resolve pinned Chromium release metadata"
        )
        pin_file = ROOT / "conn/apps/gpui/scripts/chromium-pin.json"

        def run_cef_lookup(http_status, body_obj, exit_code=0):
            with tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                work = tmp_path / "gpui"
                (work / "scripts").mkdir(parents=True)
                shutil.copy(pin_file, work / "scripts/chromium-pin.json")
                bin_dir = tmp_path / "bin"
                bin_dir.mkdir()
                resp_file = tmp_path / "resp.txt"
                resp_text = f"HTTP/2.0 {http_status} Status\r\nContent-Type: application/json\r\n\r\n{json.dumps(body_obj)}"
                resp_file.write_text(resp_text)
                stub = bin_dir / "gh"
                stub.write_text(
                    "#!/usr/bin/env bash\n"
                    f'cat "{resp_file}"\n'
                    f"exit {exit_code}\n"
                )
                stub.chmod(0o755)
                gh_out = tmp_path / "github_output"
                gh_out.write_text("")
                env = {
                    "PATH": f"{bin_dir}:/usr/bin:/bin:/sbin",
                    "GITHUB_OUTPUT": str(gh_out),
                    "GH_TOKEN": "stub",
                }
                proc = subprocess.run(["bash", "-c", cef_lookup], cwd=work, env=env, capture_output=True, text=True)
                parsed = dict(line.split("=", 1) for line in gh_out.read_text().splitlines() if "=" in line)
                return proc, parsed

        good_release = {
            "tag_name": sample_cef_tag,
            "draft": False,
            "prerelease": True,
            "assets": [{
                "name": "conn-cef-macos-arm64.zip",
                "state": "uploaded",
                "browser_download_url": sample_cef_url,
                "digest": f"sha256:{sample_cef_sha}",
                "size": sample_cef_bytes,
            }],
        }
        proc, parsed = run_cef_lookup(200, good_release, exit_code=0)
        self.assertEqual(proc.returncode, 0, (proc.stdout, proc.stderr))
        self.assertEqual(parsed, {
            "cef_pin_status": "pinned",
            "cef_release_tag": "cef-156.0.26-g8ea0c73",
            "cef_version": sample_cef_version,
            "cef_archive_sha256": sample_cef_sha,
            "cef_archive_bytes": str(sample_cef_bytes),
        })

        # Bootstrap HTTP 404: succeeds cleanly as unpinned-bootstrap with empty pins.
        proc, parsed = run_cef_lookup(404, {"message": "Not Found"}, exit_code=1)
        self.assertEqual(proc.returncode, 0, (proc.stdout, proc.stderr))
        self.assertIn("::notice::", proc.stdout)
        self.assertIn("never signable", proc.stdout)
        self.assertEqual(parsed, {
            "cef_pin_status": "unpinned-bootstrap",
            "cef_release_tag": "cef-156.0.26-g8ea0c73",
            "cef_version": "",
            "cef_archive_sha256": "",
            "cef_archive_bytes": "",
        })

        # Corrupt / non-404 API failures fail closed.
        for label, status, body, rc in (
            ("http 500", 500, {"message": "Internal Server Error"}, 1),
            ("http 403", 403, {"message": "Forbidden"}, 1),
            ("draft release", 200, good_release | {"draft": True}, 0),
            ("non-prerelease", 200, good_release | {"prerelease": False}, 0),
            ("wrong tag", 200, good_release | {"tag_name": "cef-other"}, 0),
            ("missing asset", 200, good_release | {"assets": []}, 0),
            ("extra release asset", 200, good_release | {"assets": [good_release["assets"][0], {"name": "extra.txt", "state": "uploaded"}]}, 0),
            ("wrong asset name", 200, good_release | {"assets": [good_release["assets"][0] | {"name": "other.zip"}]}, 0),
            ("wrong browser_download_url", 200, good_release | {"assets": [good_release["assets"][0] | {"browser_download_url": "https://evil.example/conn-cef-macos-arm64.zip"}]}, 0),
            ("missing browser_download_url", 200, good_release | {"assets": [{k: v for k, v in good_release["assets"][0].items() if k != "browser_download_url"}]}, 0),
            ("un-uploaded asset", 200, good_release | {"assets": [good_release["assets"][0] | {"state": "starter"}]}, 0),
            ("missing digest", 200, good_release | {"assets": [good_release["assets"][0] | {"digest": None}]}, 0),
            ("bad digest prefix", 200, good_release | {"assets": [good_release["assets"][0] | {"digest": sample_cef_sha}]}, 0),
            ("digest equals upstream tarball", 200, good_release | {"assets": [good_release["assets"][0] | {"digest": f"sha256:{json.loads(pin_file.read_text())['upstream_sha256']}"}]}, 0),
            ("zero size", 200, good_release | {"assets": [good_release["assets"][0] | {"size": 0}]}, 0),
            ("below min size", 200, good_release | {"assets": [good_release["assets"][0] | {"size": 139_999_999}]}, 0),
            ("oversized asset", 200, good_release | {"assets": [good_release["assets"][0] | {"size": 256 * 1024 * 1024 + 1}]}, 0),
        ):
            with self.subTest(cef_lookup_negative=label):
                proc, _ = run_cef_lookup(status, body, exit_code=rc)
                self.assertNotEqual(proc.returncode, 0, label)

        # ---- 3c. iOS verify ----
        ios_verify = next(
            s["run"] for s in wf["jobs"]["verify-ios"]["steps"]
            if s.get("name") == "Verify iOS provenance and bundle"
        )

        def make_ios_macho(*, platform=2, magic=0xFEEDFACF, cputype=0x0100000C, filetype=2):
            import struct
            lc = struct.pack("<IIIIII", 0x32, 24, platform, 0x001B0000, 0x001B0000, 0)
            hdr = struct.pack("<IIIIIIII", magic, cputype, 0, filetype, 1, len(lc), 0, 0)
            return hdr + lc

        def run_ios(mutate=None):
            with tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                work = tmp_path / "work"
                verified = work / "verified"
                verified.mkdir(parents=True)
                runner_temp = tmp_path / "temp"
                runner_temp.mkdir()
                fixtures = tmp_path / "fixtures"
                fixtures.mkdir()
                bin_dir = tmp_path / "bin"
                bin_dir.mkdir()
                write_gh_stub(bin_dir, fixtures)

                version = "0.1.0"
                zip_name = f"conn-{version}-ios-arm64-unsigned.zip"
                plist_obj = {
                    "CFBundleIdentifier": "com.example.wrong" if mutate == "wrong_bundle_id" else "com.nckrtl.conn.ios",
                    "CFBundleExecutable": "Conn",
                    "CFBundlePackageType": "APPL",
                    "CFBundleShortVersionString": version,
                    "CFBundleSupportedPlatforms": ["iPhoneSimulator"] if mutate == "sim_plist_platform" else ["iPhoneOS"],
                    "UIDeviceFamily": [1, 2],
                    "OrbitAppCommit": "0" * 40 if mutate == "wrong_commit" else sha,
                }
                if mutate == "disallowed_cef_key":
                    plist_obj["CefRuntimeVersion"] = "1.0"
                macho = (
                    make_ios_macho(platform=7) if mutate == "sim_macho"
                    else make_ios_macho(platform=1) if mutate == "macos_macho"
                    else make_ios_macho(magic=0xCAFEBABE) if mutate == "fat_macho"
                    else make_ios_macho()
                )
                buf = io.BytesIO()
                with zipfile.ZipFile(buf, "w") as zf:
                    zf.writestr("Conn.app/Info.plist", plistlib.dumps(plist_obj))
                    zf.writestr("Conn.app/Conn", macho)
                    zf.writestr("Conn.app/PkgInfo", b"APPL????")
                    # The app embeds WebRTC and no other framework.
                    webrtc = "Conn.app/Frameworks/WebRTC.framework/"
                    if mutate == "webrtc_file":
                        zf.writestr(webrtc.rstrip("/"), make_ios_macho(filetype=6))
                    elif mutate != "webrtc_missing":
                        for folder in ("Conn.app/Frameworks/", webrtc):
                            zf.writestr(folder, b"")
                        zf.writestr(webrtc + "Info.plist", b"plist")
                        zf.writestr(webrtc + "WebRTC", (
                            make_ios_macho(filetype=6, platform=7) if mutate == "webrtc_sim"
                            else make_ios_macho(filetype=6, magic=0xCAFEBABE) if mutate == "webrtc_fat"
                            else make_ios_macho() if mutate == "webrtc_executable"
                            else make_ios_macho(filetype=6)
                        ))
                    if mutate == "webrtc_stray_macho":
                        zf.writestr(webrtc + "helper", make_ios_macho(filetype=6))
                    if mutate == "webrtc_nested_framework":
                        zf.writestr(webrtc + "Frameworks/Bad.framework/Bad", b"bad")
                    if mutate == "webrtc_codesig":
                        zf.writestr(webrtc + "_CodeSignature/CodeResources", b"sig")
                    if mutate == "frameworks_dylib":
                        zf.writestr("Conn.app/Frameworks/libbad.dylib", b"bad")
                    if mutate == "codesig":
                        zf.writestr("Conn.app/_CodeSignature/CodeResources", b"sig")
                    if mutate == "mobileprovision":
                        zf.writestr("Conn.app/embedded.mobileprovision", b"prov")
                    if mutate == "nested_framework":
                        zf.writestr("Conn.app/Frameworks/Bad.framework/Bad", b"bad")
                    if mutate == "nested_appex":
                        zf.writestr("Conn.app/PlugIns/Ext.appex/Info.plist", b"bad")
                    if mutate == "stray_macho":
                        zf.writestr("Conn.app/helper", make_ios_macho())
                zip_bytes = buf.getvalue()
                (verified / zip_name).write_bytes(zip_bytes)
                zip_sha = sha256_bytes(zip_bytes)
                (fixtures / f"att-{zip_name}.json").write_text(json.dumps(make_attestation(zip_name, zip_sha)))
                gh_out = tmp_path / "github_output"
                gh_out.write_text("")
                env = {
                    "PATH": f"{bin_dir}:/usr/bin:/bin:/sbin",
                    "GITHUB_SHA": sha,
                    "GITHUB_RUN_ID": run_id,
                    "GITHUB_RUN_ATTEMPT": run_attempt,
                    "GITHUB_OUTPUT": str(gh_out),
                    "RUNNER_TEMP": str(runner_temp),
                    "VERSION": version,
                    "GH_TOKEN": "stub",
                }
                proc = subprocess.run(["bash", "-c", ios_verify], cwd=work, env=env, capture_output=True, text=True)
                return proc, gh_out.read_text()

        proc, out = run_ios()
        self.assertEqual(proc.returncode, 0, (proc.stdout, proc.stderr))
        self.assertIn("zip_name=conn-0.1.0-ios-arm64-unsigned.zip", out)
        for bad in (
            "wrong_bundle_id",
            "sim_plist_platform",
            "wrong_commit",
            "disallowed_cef_key",
            "sim_macho",
            "macos_macho",
            "fat_macho",
            "codesig",
            "mobileprovision",
            "nested_framework",
            "nested_appex",
            "stray_macho",
            "webrtc_missing",
            "webrtc_file",
            "webrtc_sim",
            "webrtc_fat",
            "webrtc_executable",
            "webrtc_stray_macho",
            "webrtc_nested_framework",
            "webrtc_codesig",
            "frameworks_dylib",
        ):
            with self.subTest(ios_negative=bad):
                proc, _ = run_ios(bad)
                self.assertNotEqual(proc.returncode, 0, bad)

        # ---- 4. Artifact confirmation step (Conn Server, Orbit Agent, Conn):
        #      normalizes bare hex vs sha256: prefix, retries ONLY transient read-after-upload
        #      metadata 404 / list-visibility lag with short bounded backoff, never re-uploads,
        #      never retries auth/5xx/malformed/mismatched responses, and isolates attempt 2
        #      from orphaned attempt 1 artifacts ----
        tech_confirm = next(
            s["run"] for s in wf["jobs"]["verify-agent"]["steps"]
            if s.get("name") == "Confirm verified Orbit Agent artifact record"
        )
        cmd_confirm = next(
            s["run"] for s in wf["jobs"]["verify-conn"]["steps"]
            if s.get("name") == "Confirm verified Conn artifact record"
        )
        orbit_confirm = next(
            s["run"] for s in wf["jobs"]["verify-orbit"]["steps"]
            if s.get("name") == "Confirm verified Orbit artifact record"
        )
        ios_confirm = next(
            s["run"] for s in wf["jobs"]["verify-ios"]["steps"]
            if s.get("name") == "Confirm verified iOS artifact record"
        )

        # Confirm uses a single YAML scalar run anchor (&confirm_verified_artifact) on Conn Server
        # aliased by every other target (never << merge keys).
        raw_wf = (WORKFLOWS / "apple-signing-inputs.yml").read_text(encoding="utf-8")
        self.assertEqual(raw_wf.count("run: &confirm_verified_artifact |"), 1)
        self.assertEqual(raw_wf.count("run: *confirm_verified_artifact"), 5)
        self.assertNotRegex(raw_wf, r"(?m)^\s*<<\s*:")
        self.assertEqual(conn_server_confirm, tech_confirm)
        self.assertEqual(conn_server_confirm, cmd_confirm)
        self.assertEqual(conn_server_confirm, orbit_confirm)
        self.assertEqual(conn_server_confirm, remote_confirm)
        self.assertEqual(conn_server_confirm, ios_confirm)

        confirm_targets = {
            "conn-server": (
                conn_server_confirm,
                "conn-server-darwin-arm64",
                "### Verified Conn Server Signing Input",
                {
                    "ZIP_NAME": "conn-server-0.7.7-macos-arm64-unsigned.zip",
                    "ZIP_SHA256": "c" * 64,
                    "ZIP_BYTES": "1234",
                    "MANIFEST_NAME": "conn-server-0.7.7-macos-arm64-unsigned.json",
                    "MANIFEST_SHA256": "d" * 64,
                    "MANIFEST_BYTES": "567",
                },
            ),
            "agent": (
                tech_confirm,
                "agent-darwin-arm64",
                "### Verified Orbit Agent Signing Input",
                {
                    "ARCHIVE_NAME": f"orbit-agent-{sha}-darwin-arm64.zip",
                    "ARCHIVE_SHA256": "c" * 64,
                    "ARCHIVE_BYTES": "1234",
                },
            ),
            "conn": (
                cmd_confirm,
                "conn-darwin-arm64",
                "### Verified Conn Signing Input (Pinned CEF Release)",
                {
                    "ZIP_NAME": "conn-gpui-0.1.0-macos-arm64-unsigned.zip",
                    "ZIP_SHA256": "c" * 64,
                    "ZIP_BYTES": "1234",
                    "CEF_PIN_STATUS": "pinned",
                    "CEF_RELEASE_TAG": sample_cef_tag,
                },
            ),
            "remote-control": (
                remote_confirm,
                "remote-control-darwin-arm64",
                "### Verified Remote Control Signing Input",
                {"ZIP_NAME": remote_name, "ZIP_SHA256": "c" * 64, "ZIP_BYTES": "1234"},
            ),
            "orbit": (
                orbit_confirm,
                "orbit-darwin-arm64",
                "### Verified Orbit Signing Input",
                {
                    "ZIP_NAME": "orbit-0.1.0-macos-arm64-unsigned.zip",
                    "ZIP_SHA256": "c" * 64,
                    "ZIP_BYTES": "1234",
                },
            ),
            "ios": (
                ios_confirm,
                "conn-ios-arm64",
                "### Verified iOS Signing Input",
                {
                    "ZIP_NAME": "conn-0.1.0-ios-arm64-unsigned.zip",
                    "ZIP_SHA256": "c" * 64,
                    "ZIP_BYTES": "1234",
                },
            ),
        }

        def http_resp(status: int, body: str, *, reason: str = "Status", rc: int | None = None, stderr: str = ""):
            if rc is None:
                rc = 0 if status == 200 else 1
            if not stderr and rc != 0:
                stderr = f"gh: {reason} (HTTP {status})\n"
            return {
                "stdout": f"HTTP/2.0 {status} {reason}\r\nContent-Type: application/json\r\n\r\n{body}",
                "stderr": stderr,
                "rc": rc,
            }

        def run_confirm(
            upload_digest,
            *,
            target="conn-server",
            duplicate=False,
            expired=False,
            wrong_branch=False,
            wrong_sha=False,
            artifact_responses=None,
            run_artifacts_responses=None,
            prior_attempt_artifact=False,
            artifact_name_override=None,
            token="ghs_test_secret_token_never_echo",
        ):
            script, target_slug, summary_heading, extra_env = confirm_targets[target]
            with tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                runner_temp = tmp_path / "temp"
                runner_temp.mkdir()
                fixtures = tmp_path / "fixtures"
                fixtures.mkdir()
                bin_dir = tmp_path / "bin"
                bin_dir.mkdir()

                art_name = artifact_name_override or f"apple-signing-verified-{target_slug}-{run_id}-{run_attempt}"
                art_id = 424242
                canonical_digest = "sha256:" + "b" * 64
                record = {
                    "id": art_id,
                    "name": art_name,
                    "expired": expired,
                    "digest": canonical_digest,
                    "workflow_run": {
                        "id": int(run_id),
                        "head_sha": ("0" * 40) if wrong_sha else sha,
                        "head_branch": "feature" if wrong_branch else "main",
                    },
                }
                if artifact_responses is None:
                    artifact_responses = [http_resp(200, json.dumps(record), reason="OK")]
                if run_artifacts_responses is None:
                    artifacts_list = [record, record] if duplicate else [record]
                    if prior_attempt_artifact:
                        prior = dict(
                            record,
                            id=art_id - 1,
                            name=f"apple-signing-verified-{target_slug}-{run_id}-1",
                            digest="sha256:" + "9" * 64,
                        )
                        artifacts_list = [prior, *artifacts_list]
                    run_artifacts_responses = [
                        {"stdout": json.dumps([{"artifacts": artifacts_list}]), "stderr": "", "rc": 0}
                    ]

                # Prepare the response queues here so each gh call can replay exact bytes
                # without starting another Python interpreter to decode the same fixtures.
                for key, responses in (("artifact", artifact_responses), ("run-artifacts", run_artifacts_responses)):
                    for index, response in enumerate(responses):
                        for stream in ("stdout", "stderr"):
                            (fixtures / f"{key}.{index}.{stream}").write_text(response.get(stream, ""))
                        (fixtures / f"{key}.{index}.rc").write_text(str(response.get("rc", 0)))
                (fixtures / "calls.log").write_text("")
                (fixtures / "sleeps.log").write_text("")

                gh_stub = bin_dir / "gh"
                gh_stub.write_text(dedent("""\
                    #!/usr/bin/env bash
                    set -euo pipefail
                    cd "${0%/*}/../fixtures"
                    [[ ${1:-} == api ]] || { echo "unexpected gh invocation: $*" >&2; exit 99; }
                    key=artifact
                    for arg in "$@"; do
                        if [[ $arg == */actions/runs/* && $arg == */artifacts* ]]; then key=run-artifacts; fi
                    done
                    echo "$key" >> calls.log
                    index=0
                    if [[ -f $key.index ]]; then index=$(<"$key.index"); fi
                    # Repeat the last response when the workflow retries.
                    if [[ -f $key.$((index + 1)).rc ]]; then echo "$((index + 1))" > "$key.index"; fi
                    cat "$key.$index.stdout"
                    if [[ -s $key.$index.stderr ]]; then cat "$key.$index.stderr" >&2; fi
                    exit "$(<"$key.$index.rc")"
                    """))
                gh_stub.chmod(0o755)

                sleep_stub = bin_dir / "sleep"
                sleep_stub.write_text(
                    "#!/usr/bin/env bash\n"
                    f'printf "%s\\n" "$1" >> "{fixtures}/sleeps.log"\n'
                )
                sleep_stub.chmod(0o755)

                gh_out = tmp_path / "github_output"
                gh_out.write_text("")
                gh_sum = tmp_path / "github_summary"
                gh_sum.write_text("")
                env = {
                    "PATH": f"{bin_dir}:/usr/bin:/bin:/sbin",
                    "GITHUB_SHA": sha,
                    "GITHUB_RUN_ID": run_id,
                    "GITHUB_RUN_ATTEMPT": run_attempt,
                    "GITHUB_OUTPUT": str(gh_out),
                    "GITHUB_STEP_SUMMARY": str(gh_sum),
                    "RUNNER_TEMP": str(runner_temp),
                    "GH_TOKEN": token,
                    "ARTIFACT_NAME": art_name,
                    "ARTIFACT_ID": str(art_id),
                    "ARTIFACT_DIGEST": upload_digest,
                    **extra_env,
                }
                proc = subprocess.run(["bash", "-c", script], cwd=tmp_path, env=env, capture_output=True, text=True)
                calls = [line for line in (fixtures / "calls.log").read_text().splitlines() if line]
                sleeps = [line for line in (fixtures / "sleeps.log").read_text().splitlines() if line]
                summary = gh_sum.read_text()
                self.assertNotIn(token, proc.stdout)
                self.assertNotIn(token, proc.stderr)
                self.assertNotIn(token, summary)
                if proc.returncode == 0:
                    self.assertIn(summary_heading, summary)
                else:
                    # Never write a verified summary after a failed confirm.
                    self.assertEqual(summary, "")
                return proc, gh_out.read_text(), calls, sleeps

        # Accepts both bare 64-hex (actions/upload-artifact output) and sha256:-prefixed digest with 0 sleeps.
        for digest_in in ("b" * 64, "sha256:" + "b" * 64):
            proc, out, calls, sleeps = run_confirm(digest_in)
            self.assertEqual(proc.returncode, 0, (proc.stdout, proc.stderr))
            self.assertEqual(calls, ["artifact", "run-artifacts"])
            self.assertEqual(sleeps, [])
            self.assertIn("artifact_id=424242\n", out)
            self.assertIn("artifact_digest=sha256:" + "b" * 64 + "\n", out)

        # Transient read-after-upload 404 -> valid succeeds with short bounded backoff across all 4 targets.
        for target_key in ("conn-server", "agent", "conn", "orbit"):
            target_slug = confirm_targets[target_key][1]
            art_name = f"apple-signing-verified-{target_slug}-{run_id}-{run_attempt}"
            valid_record = {
                "id": 424242,
                "name": art_name,
                "expired": False,
                "digest": "sha256:" + "b" * 64,
                "workflow_run": {"id": int(run_id), "head_sha": sha, "head_branch": "main"},
            }
            with self.subTest(transient_404_target=target_key):
                proc, out, calls, sleeps = run_confirm(
                    "b" * 64,
                    target=target_key,
                    artifact_responses=[
                        http_resp(404, '{"message":"Not Found"}', reason="Not Found"),
                        http_resp(404, '{"message":"Not Found"}', reason="Not Found"),
                        http_resp(200, json.dumps(valid_record), reason="OK"),
                    ],
                    run_artifacts_responses=[
                        {"stdout": json.dumps([{"artifacts": []}]), "stderr": "", "rc": 0},
                        {"stdout": json.dumps([{"artifacts": [valid_record]}]), "stderr": "", "rc": 0},
                    ],
                )
                self.assertEqual(proc.returncode, 0, (target_key, proc.stdout, proc.stderr))
                self.assertEqual(calls, ["artifact", "artifact", "artifact", "run-artifacts", "run-artifacts"])
                self.assertEqual(sleeps, ["0.5", "1", "2"])
                self.assertIn(f"artifact_name={art_name}\n", out)

        # List-only transient HTTP 404 -> valid retries ONLY the run-artifacts endpoint (never re-fetches artifact by ID).
        for target_key in ("conn-server", "agent", "conn", "orbit"):
            target_slug = confirm_targets[target_key][1]
            art_name = f"apple-signing-verified-{target_slug}-{run_id}-{run_attempt}"
            valid_record = {
                "id": 424242,
                "name": art_name,
                "expired": False,
                "digest": "sha256:" + "b" * 64,
                "workflow_run": {"id": int(run_id), "head_sha": sha, "head_branch": "main"},
            }
            with self.subTest(list_only_404_target=target_key):
                proc, out, calls, sleeps = run_confirm(
                    "b" * 64,
                    target=target_key,
                    run_artifacts_responses=[
                        {"stdout": "", "stderr": "gh: Not Found (HTTP 404)\n", "rc": 1},
                        {"stdout": json.dumps([{"artifacts": [valid_record]}]), "stderr": "", "rc": 0},
                    ],
                )
                self.assertEqual(proc.returncode, 0, (target_key, proc.stdout, proc.stderr))
                self.assertEqual(calls, ["artifact", "run-artifacts", "run-artifacts"])
                self.assertEqual(sleeps, ["0.5"])
                self.assertIn(f"artifact_name={art_name}\n", out)

        # Unexpected artifact name prefix fails closed before writing any summary.
        proc, _, calls, sleeps = run_confirm(
            "b" * 64,
            target="conn-server",
            artifact_name_override=f"apple-signing-verified-unknown-darwin-arm64-{run_id}-{run_attempt}",
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertEqual(sleeps, [])

        # Full rerun (attempt 2): coexisting orphaned attempt-1 artifact in run-artifacts does not confuse attempt 2.
        proc, _, calls, sleeps = run_confirm("b" * 64, target="agent", prior_attempt_artifact=True)
        self.assertEqual(proc.returncode, 0, (proc.stdout, proc.stderr))
        self.assertEqual(calls, ["artifact", "run-artifacts"])
        self.assertEqual(sleeps, [])

        # Persistent 404 exhausts the bounded retry schedule and fails closed.
        proc, _, calls, sleeps = run_confirm(
            "b" * 64,
            target="agent",
            artifact_responses=[http_resp(404, '{"message":"Not Found"}', reason="Not Found")],
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertEqual(calls, ["artifact"] * 6)
        self.assertEqual(sleeps, ["0.5", "1", "2", "4", "8"])

        # Persistent absence in run-artifacts exhausts the bounded retry schedule without re-fetching artifact by ID.
        proc, _, calls, sleeps = run_confirm(
            "b" * 64,
            target="agent",
            run_artifacts_responses=[{"stdout": json.dumps([{"artifacts": []}]), "stderr": "", "rc": 0}],
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertEqual(calls, ["artifact", *(["run-artifacts"] * 6)])
        self.assertEqual(sleeps, ["0.5", "1", "2", "4", "8"])

        # Mismatches and duplicates fail immediately with ZERO retries / ZERO sleeps.
        for label, kwargs in (
            ("digest mismatch", {"upload_digest": "e" * 64}),
            ("duplicate artifact in run list", {"upload_digest": "b" * 64, "duplicate": True}),
            ("expired artifact", {"upload_digest": "b" * 64, "expired": True}),
            ("wrong branch", {"upload_digest": "b" * 64, "wrong_branch": True}),
            ("wrong head_sha", {"upload_digest": "b" * 64, "wrong_sha": True}),
            (
                "mismatched id in run list",
                {
                    "upload_digest": "b" * 64,
                    "run_artifacts_responses": [{
                        "stdout": json.dumps([{
                            "artifacts": [{
                                "id": 999999,
                                "name": f"apple-signing-verified-conn-server-darwin-arm64-{run_id}-{run_attempt}",
                                "expired": False,
                                "digest": "sha256:" + "b" * 64,
                            }]
                        }]),
                        "stderr": "",
                        "rc": 0,
                    }],
                },
            ),
            (
                "expired entry in run list",
                {
                    "upload_digest": "b" * 64,
                    "run_artifacts_responses": [{
                        "stdout": json.dumps([{
                            "artifacts": [{
                                "id": 424242,
                                "name": f"apple-signing-verified-conn-server-darwin-arm64-{run_id}-{run_attempt}",
                                "expired": True,
                                "digest": "sha256:" + "b" * 64,
                            }]
                        }]),
                        "stderr": "",
                        "rc": 0,
                    }],
                },
            ),
        ):
            with self.subTest(confirm_mismatch=label):
                proc, _, _, sleeps = run_confirm(**kwargs)
                self.assertNotEqual(proc.returncode, 0, label)
                self.assertEqual(sleeps, [], label)

        # Non-retryable errors (auth 401/403, 500, network, malformed headers/JSON) fail immediately with 0 sleeps.
        for label, kwargs in (
            ("http 401 unauthorized", {"artifact_responses": [http_resp(401, '{"message":"Bad credentials"}', reason="Unauthorized")]}),
            ("http 403 forbidden", {"artifact_responses": [http_resp(403, '{"message":"Forbidden"}', reason="Forbidden")]}),
            ("http 500 server error", {"artifact_responses": [http_resp(500, '{"message":"Internal Server Error"}', reason="Internal Server Error")]}),
            ("http 404 with zero exit code (bogus)", {"artifact_responses": [http_resp(404, '{"message":"Not Found"}', reason="Not Found", rc=0)]}),
            ("network error without http status", {"artifact_responses": [{"stdout": "", "stderr": "error connecting to api.github.com\n", "rc": 1}]}),
            ("missing header/body separator", {"artifact_responses": [{"stdout": "HTTP/2.0 200 OK\r\nno-blank-line", "stderr": "", "rc": 0}]}),
            ("malformed artifact json", {"artifact_responses": [http_resp(200, "{not-json", reason="OK")]}),
            ("non-object artifact json", {"artifact_responses": [http_resp(200, "[]", reason="OK")]}),
            ("run-artifacts http 403", {"run_artifacts_responses": [{"stdout": "", "stderr": "gh: Forbidden (HTTP 403)\n", "rc": 1}]}),
            ("run-artifacts http 500", {"run_artifacts_responses": [{"stdout": "", "stderr": "gh: Internal Server Error (HTTP 500)\n", "rc": 1}]}),
            ("run-artifacts malformed json", {"run_artifacts_responses": [{"stdout": "{bad", "stderr": "", "rc": 0}]}),
            ("run-artifacts wrong schema", {"run_artifacts_responses": [{"stdout": "[123]", "stderr": "", "rc": 0}]}),
        ):
            with self.subTest(confirm_nonretryable=label):
                proc, _, calls, sleeps = run_confirm("b" * 64, **kwargs)
                self.assertNotEqual(proc.returncode, 0, label)
                self.assertEqual(sleeps, [], label)
                if "artifact_responses" in kwargs:
                    self.assertEqual(calls, ["artifact"], label)
                else:
                    self.assertEqual(calls, ["artifact", "run-artifacts"], label)


CONN_SERVER_WORKFLOW = WORKFLOWS / "conn-server-linux.yml"
CONN_SERVER_BUILD = WORKFLOWS / "conn-server-linux-build.yml"
SIGNING_RS = ROOT / "crates/hub-projects/src/github/release/signing.rs"
PINNED_ACTION = re.compile(r"^[\w.-]+/[\w.-]+(?:/[\w.-]+)?@[0-9a-f]{40}$")


def main_push_workflows():
    """Every workflow GitHub starts for a push to main, by file name."""
    found = {}
    for path in sorted(WORKFLOWS.glob("*.yml")):
        document = load(path.name)
        push = (document.get("on") or {}).get("push") if isinstance(document.get("on"), dict) else None
        if isinstance(push, dict) and "main" in (push.get("branches") or []):
            found[path.name] = document
    return found


def as_list(needs):
    return [needs] if isinstance(needs, str) else list(needs or [])


def run_step(script, env, *, cwd=None):
    """A workflow `run:` script under bash with GitHub's output and summary files; returns
    (exit status, outputs, summary, stderr)."""
    with tempfile.TemporaryDirectory() as folder:
        output, summary = Path(folder) / "output", Path(folder) / "summary"
        output.touch()
        summary.touch()
        done = subprocess.run(["bash", "-e", "-c", script], cwd=cwd or folder, capture_output=True, text=True,
                              env={"PATH": os.environ["PATH"], "HOME": folder, "GITHUB_OUTPUT": str(output),
                                   "GITHUB_STEP_SUMMARY": str(summary), **env})
        return done.returncode, output.read_text(), summary.read_text(), done.stdout + done.stderr


class ConnServerWorkflowTests(unittest.TestCase):
    """The Linux Conn Server's main publication (conn-server-linux.yml), its shared build
    (conn-server-linux-build.yml) and ci.yml's pull request and merge group check."""

    def conn_server(self):
        self.assertTrue(CONN_SERVER_WORKFLOW.exists(), "no workflow publishes the Linux Conn Server on main")
        return load("conn-server-linux.yml")

    def build(self):
        self.assertTrue(CONN_SERVER_BUILD.exists(), "no shared Linux Conn Server build workflow")
        return load("conn-server-linux-build.yml")

    def steps(self, job):
        return {step.get("name") or step.get("uses"): step for step in job["steps"]}

    # ---- the original omission ----------------------------------------------------------------

    def test_a_conn_server_only_main_push_has_a_publisher_for_the_linux_conn_server(self):
        """At the base commit no workflow GitHub starts for a main push uploads a Linux Conn Server asset,
        so a Conn Server-only merge produced nothing for Orbit to distribute."""
        publishers = {name for name, document in main_push_workflows().items()
                      for job in (document.get("jobs") or {}).values()
                      for step in job.get("steps") or []
                      if "github.py conn-server-publish" in str(step.get("run", ""))}
        self.assertEqual(publishers, {"conn-server-linux.yml"})
        # ci.yml publishes only the Hub and the Agent: its publish job never names a Conn Server asset.
        self.assertNotIn("conn-server", str(load("ci.yml")["jobs"]["publish"]).lower())
        # The selector maps a Conn Server-only change to a main-push release of the Linux Conn Server.
        import release_selection as rs
        self.assertIn(".github/workflows/conn-server-linux.yml", rs.PACKAGING)
        self.assertEqual(rs.PACKAGING[".github/workflows/conn-server-linux.yml"][0], (rs.CONN_SERVER_LINUX,))

    # ---- triggers, trust and permissions -------------------------------------------------------

    def test_conn_server_workflow_runs_only_for_trusted_main_pushes(self):
        conn_server = self.conn_server()
        self.assertEqual(conn_server["on"], {"push": {"branches": ["main"]}})
        self.assertNotIn("concurrency", conn_server)  # a pending group would drop an eligible publication
        self.assertEqual(conn_server["permissions"], {})
        plan_if = conn_server["jobs"]["plan"]["if"]
        from test_publishing import evaluate
        good = {"github.repository": "hardimpactdev/orbit", "github.event_name": "push", "github.ref": "refs/heads/main"}
        self.assertTrue(evaluate(plan_if, good))
        for change in ({"github.repository": "fork/orbit"}, {"github.event_name": "pull_request"},
                       {"github.event_name": "workflow_dispatch"}, {"github.ref": "refs/heads/other"},
                       {"github.ref": "refs/tags/conn-server-v1.0.0"}):
            self.assertFalse(evaluate(plan_if, good | change), change)
        for name, job in conn_server["jobs"].items():
            for need in as_list(job.get("needs")):
                self.assertIn(need, conn_server["jobs"], name)
            if "needs" in job:
                self.assertIn("plan", as_list(job["needs"]), name)

    def test_write_access_is_confined_to_publication_and_retention(self):
        conn_server = self.conn_server()
        writers = {name for name, job in conn_server["jobs"].items() if (job.get("permissions") or {}).get("contents") == "write"}
        self.assertEqual(writers, {"publish", "prune"})
        for name, job in conn_server["jobs"].items():
            permissions = job.get("permissions")
            self.assertIsInstance(permissions, dict, name)
            if name == "checks":  # read-only: protected-checks lookup
                self.assertEqual(permissions, {"contents": "read", "actions": "read"})
            else:
                self.assertLessEqual(set(permissions), {"contents"}, name)
        self.assertEqual(self.build()["permissions"], {"contents": "read"})
        for name, job in self.build()["jobs"].items():
            self.assertEqual(job["permissions"], {"contents": "read"}, name)
        text = CONN_SERVER_WORKFLOW.read_text() + CONN_SERVER_BUILD.read_text()
        self.assertIsNone(re.search(r"\$\{\{[^}]*secrets\.", text))
        # The verifier, which runs the downloaded executable, has no token in any step.
        verify = conn_server["jobs"]["verify"]
        self.assertNotIn("GH_TOKEN", str(verify))
        self.assertNotIn("github.token", str(verify))
        self.assertIn("token set", (ROOT / "conn/apps/server/tools/release/conn-server-verify.sh").read_text())

    def test_hosted_pinned_and_without_persisted_credentials(self):
        for document, name in ((self.conn_server(), "conn-server-linux.yml"), (self.build(), "conn-server-linux-build.yml")):
            for job_name, job in document["jobs"].items():
                if "uses" in job:
                    self.assertEqual(job["uses"], "./.github/workflows/conn-server-linux-build.yml")
                    continue
                self.assertEqual(job["runs-on"], "ubuntu-24.04-arm" if job_name.endswith("-aarch64") else "ubuntu-24.04", (name, job_name))
                self.assertIsNone(runner_policy_problem(name, job_name, job["runs-on"]))
                for step in job["steps"]:
                    if "uses" in step:
                        self.assertRegex(step["uses"], PINNED_ACTION, (name, job_name))
                    if step.get("uses", "").startswith("actions/checkout@"):
                        self.assertIs(step["with"]["persist-credentials"], False, (name, job_name))

    # ---- the shared build ----------------------------------------------------------------------

    def test_build_reuses_the_release_linux_pins_and_locked_steps(self):
        build, release = self.build(), load("conn-server-release.yml")
        self.assertEqual(set(build["on"]), {"workflow_call"})
        self.assertEqual(build["env"]["RUST_TOOLCHAIN"], release["env"]["RUST_TOOLCHAIN"])
        self.assertEqual(build["env"]["NODE_VERSION"], release["env"]["NODE_VERSION"])
        self.assertEqual(build["env"]["NODE_VERSION"], "26.12.1")
        self.assertEqual(build["env"]["RUST_TOOLCHAIN"], "1.99.1")
        self.assertIn('channel = "1.99.1"', (ROOT / "conn/apps/server/rust-toolchain.toml").read_text())
        self.assertEqual(str(build["env"]["CARGO_INCREMENTAL"]), "0")
        archive = self.steps(build["jobs"]["archive"])
        release_linux = self.steps(release["jobs"]["linux"])
        for name in ("Checkout", "Setup Rust", "Install musl tools", "Setup Node"):
            self.assertEqual(archive[name]["uses"] if "uses" in archive[name] else archive[name]["run"],
                             release_linux[name]["uses"] if "uses" in release_linux[name] else release_linux[name]["run"], name)
        # The whole tree: a sparse checkout implies --filter=blob:none, whose promisor fetch has no retry.
        self.assertNotIn("sparse-checkout", archive["Checkout"]["with"])
        self.assertEqual(archive["Setup Rust"]["with"]["targets"], "x86_64-unknown-linux-musl")
        self.assertIn("cargo metadata --locked", archive["Version and commit epoch"]["run"])
        self.assertIn("git log -1 --format=%ct HEAD", archive["Version and commit epoch"]["run"])
        self.assertIn("SOURCE_DATE_EPOCH=", archive["Version and commit epoch"]["run"])
        run = archive["Build and verify the archive"]["run"]
        self.assertIn('CARGO_TARGET_DIR="$RUNNER_TEMP/target" node tools/release-tarball.mjs --platform linux-x64 --out "$RUNNER_TEMP/build-a"', run)
        self.assertLess(run.index('[[ ! -e "$RUNNER_TEMP/target" ]]'), run.index("release-tarball.mjs"))
        self.assertNotIn("--binary", run)
        self.assertIn("check-archive", run)
        self.assertIn('--sha256-file "$RUNNER_TEMP/build-a/$n_linuxTarball.sha256"', run)
        self.assertIn("sha256sum --check --strict", run)
        self.assertIn('archive="conn-server-$GITHUB_SHA-linux-x86_64.tar.gz"', run)
        self.assertIn("printf '%s  %s\\n'", run)
        self.assertIn('tools/release/conn-server-verify.sh "$RUNNER_TEMP/conn-server" "$GITHUB_SHA" "$VERSION" "$digest"', run)
        # No Rust cache: every build is clean.
        self.assertFalse([s for s in build["jobs"]["archive"]["steps"] if "cache" in s.get("uses", "")])
        self.assertTrue((ROOT / "conn/apps/server/tools/release/conn-server-verify.sh").stat().st_mode & stat.S_IXUSR)

    def test_conn_server_build_runs_once_on_main_and_uploads_verified_pair(self):
        from test_publishing import evaluate
        build = self.build()
        self.assertEqual(set(build["jobs"]), {"archive","archive-aarch64"})
        arm = self.steps(build["jobs"]["archive-aarch64"])["Upload verified pair for publication"]
        self.assertEqual(arm["with"]["name"], "conn-server-linux-aarch64-attempt-${{ github.run_attempt }}")
        self.assertEqual(arm["if"], self.steps(build["jobs"]["archive"])["Upload verified pair for publication"]["if"])
        archive_job = build["jobs"]["archive"]
        upload = self.steps(archive_job)["Upload verified pair for publication"]
        self.assertEqual(upload["with"]["name"], "conn-server-linux-x86_64-attempt-${{ github.run_attempt }}")
        for value in (True, False):
            self.assertEqual(evaluate(upload["if"], {"inputs.upload": value}), value)
        self.assertEqual(self.conn_server()["jobs"]["build"]["with"], {"upload": True})

    # ---- ci.yml independence and merge-group proof reuse ---------------------------------------

    def test_ci_never_runs_conn_server_linux_and_merge_group_reuses_proofs(self):
        ci = load("ci.yml")["jobs"]
        self.assertNotIn("conn-server-linux", surfaces.CHECK_JOBS)
        self.assertNotIn("conn-server-linux", ci)
        self.assertNotIn("conn-server-linux", ci["verdict"]["needs"])
        self.assertNotIn("conn-server-linux", ci["required"]["needs"])
        plan_run = self.steps(ci["plan"])["Plan affected surfaces"]["run"]
        self.assertNotIn("conn_server.py", plan_run)
        self.assertNotIn('selected_json != *"conn-server-linux"', plan_run)
        self.assertIn('elif [[ "$GITHUB_EVENT_NAME" == merge_group && "$clean" != true ]]; then', plan_run)
        self.assertIn('python3 tools/ci-plan/github.py proof "$tree" "$base_tree" "$digest"', plan_run)

    # ---- independence from ci.yml on main -------------------------------------------------------

    def test_no_orbit_job_depends_on_a_conn_server_job(self):
        """Traverse every workflow's needs: no ci.yml or Orbit release job ever reaches a Conn Server job,
        and conn-server-linux.yml is no callable workflow, so no aggregation can wait on it."""
        conn_server = self.conn_server()
        self.assertNotIn("workflow_call", conn_server["on"])
        for path in WORKFLOWS.glob("*.yml"):
            text = path.read_text()
            if path.name != "conn-server-linux.yml":
                self.assertNotIn("conn-server-linux.yml", re.sub(r"#.*", "", text), path.name)
            if path.name != "conn-server-linux.yml":
                self.assertNotIn("conn-server-linux-build.yml", re.sub(r"#.*", "", text), path.name)
        ci = load("ci.yml")["jobs"]
        self.assertEqual({job for job in ci if "conn-server-linux" in job}, set())
        from test_publishing import simulate_ci, required
        out = {"selected": json.dumps(["rust", "tooling"]), "releases": '["orbit-hub","orbit-agent"]',
               "hub_changed": True, "agent_changed": True, "publish": True}
        needs = simulate_ci(out)
        self.assertEqual({job for job in gate.RELEASE_JOBS if needs[job]["result"] == "success"}, set(gate.RELEASE_JOBS))
        self.assertEqual(required(needs, out), [])
        # A failed Orbit check still blocks: independence never weakens Orbit's own verdict.
        self.assertTrue(gate.verdict(needs | {"rust": {"result": "failure"}}, ["rust", "tooling"], proved=False,
                                     event="push", checks_only=True))

    def test_red_conn_server_run_keeps_the_ci_run_eligible_for_agent_signing(self):
        """signing.rs lists only the pipeline's workflow runs (`actions/workflows/{file}/runs`) and
        accepts a run only when its path equals `expected_workflow_path` (which is
        `SIGNING_WORKFLOW_PATH` for Orbit's built-in pipelines), so a failed or cancelled
        conn-server-linux.yml run for the same commit is never the latest run or attempt it judges."""
        source = SIGNING_RS.read_text()
        self.assertIn('pub const SIGNING_WORKFLOW_PATH: &str = ".github/workflows/ci.yml";', source)
        self.assertIn("run.path != expected_workflow_path", source)
        self.assertIn("SIGNING_WORKFLOW_PATH,", source)
        self.assertIn('attempt.status != "completed" || attempt.conclusion.as_deref() != Some("success")', source)
        self.assertIn("/actions/workflows/{}/runs", source)
        self.assertNotIn("conn-server-linux", source)
        path = re.search(r'SIGNING_WORKFLOW_PATH: &str = "([^"]+)"', source)[1]
        sha = "a" * 40

        def canonical(run):  # is_canonical_ci_main_push's workflow, event, branch and commit checks
            return (run["path"] == path and run["event"] == "push" and run["head_branch"] == "main"
                    and run["head_sha"] == sha and run["run_attempt"] > 0)

        def eligible(runs):  # the latest canonical run's latest attempt must be completed/success
            listed = [run for run in runs if canonical(run)]
            if not listed:
                return False
            latest = max(listed, key=lambda run: run["run_number"])
            return latest["status"] == "completed" and latest["conclusion"] == "success"

        ci_run = {"path": ".github/workflows/ci.yml", "event": "push", "head_branch": "main", "head_sha": sha,
                  "run_number": 10, "run_attempt": 1, "status": "completed", "conclusion": "success"}
        for conclusion in ("failure", "cancelled", None):
            conn_server_run = dict(ci_run, path=".github/workflows/conn-server-linux.yml", run_number=11,
                               run_attempt=2, status="completed" if conclusion else "in_progress",
                               conclusion=conclusion)
            self.assertTrue(eligible([ci_run, conn_server_run]), conclusion)
        # Failed Orbit checks still block signing.
        self.assertFalse(eligible([dict(ci_run, conclusion="failure")]))

    # ---- the main jobs: selection, publication, verification, retention ------------------------

    def test_job_graph_conditions(self):
        from test_publishing import evaluate
        jobs = self.conn_server()["jobs"]
        self.assertEqual(jobs["build"]["needs"], ["plan"])
        self.assertEqual(jobs["checks"]["needs"], "plan")
        self.assertEqual(jobs["publish"]["needs"], ["plan", "checks", "build"])
        self.assertEqual(jobs["verify"]["needs"], ["plan", "build", "publish"])
        self.assertEqual(jobs["verify-aarch64"]["needs"], ["plan", "build", "publish"])
        self.assertEqual(jobs["prune"]["needs"], ["plan", "publish", "verify", "verify-aarch64"])

        def runs(job, **values):
            context = {"needs.plan.outputs.selected": "true", "needs.plan.outputs.publish": "true",
                       "needs.checks.result": "success", "needs.build.result": "success", "needs.publish.result": "success",
                       "needs.verify.result": "success", "needs.verify-aarch64.result": "success"}
            context.update({k.replace("__", "."): v for k, v in values.items()})
            return evaluate(jobs[job]["if"], context)

        for job in ("checks", "build", "publish", "verify", "verify-aarch64", "prune"):
            self.assertTrue(runs(job), job)
            # An unrelated Orbit change gives no Conn Server result; a disabled switch publishes nothing.
            self.assertFalse(runs(job, **{"needs__plan__outputs__selected": "false"}), job)
            self.assertFalse(runs(job, **{"needs__plan__outputs__publish": "false"}), job)
            self.assertFalse(runs(job, **{"needs__plan__outputs__selected": ""}), job)
        for state in ("failure", "cancelled", "skipped"):
            self.assertFalse(runs("publish", **{"needs__build__result": state}))
            # No protected checks, no publication: a bypass push, a failed or skipped Conn Server check.
            self.assertFalse(runs("publish", **{"needs__checks__result": state}))
            self.assertFalse(runs("verify", **{"needs__publish__result": state}))
            self.assertFalse(runs("prune", **{"needs__verify__result": state}))
            self.assertFalse(runs("prune", **{"needs__verify-aarch64__result": state}))
        self.assertEqual(jobs["verify"]["name"], "Verify Linux Conn Server archive")
        for name, job in jobs.items():
            self.assertNotIn("continue-on-error", job, name)
            for step in job.get("steps") or []:
                self.assertNotIn("continue-on-error", step, name)

    def test_publication_waits_for_the_protected_checks_of_this_commit(self):
        jobs = self.conn_server()["jobs"]
        checks = jobs["checks"]
        step = self.steps(checks)["Require ci.yml's protected results for this commit"]
        self.assertIn('github.py conn-server-checks "$GITHUB_SHA"', step["run"])
        self.assertIn("pipefail", step["run"])
        self.assertEqual(checks["permissions"], {"contents": "read", "actions": "read"})
        # It waits up to github.CHECKS_WAIT_SECONDS for ci.yml's main push run, inside its own timeout.
        self.assertGreater(checks["timeout-minutes"] * 60, github.CHECKS_WAIT_SECONDS)
        self.assertNotIn("continue-on-error", str(checks))
        # Only the Conn Server waits: no ci.yml job needs this workflow (test_no_orbit_job_depends_on_a_conn_server_job).
        self.assertIn("checks", jobs["publish"]["needs"])
        ci = load("ci.yml")
        self.assertIn("merge_group", ci["on"])
        self.assertEqual(ci["jobs"]["verdict"]["name"], github.VERDICT)
        self.assertEqual(ci["jobs"]["required"]["name"], github.CHECK)

    def test_selection_reads_the_shared_decision(self):
        plan_job = self.conn_server()["jobs"]["plan"]
        run = self.steps(plan_job)["Select the Linux Conn Server"]["run"]
        self.assertIn('python3 tools/ci-plan/conn_server.py select "$base"', run)
        self.assertIn("base=all", run)
        self.assertEqual(plan_job["permissions"], {"contents": "read"})
        self.assertEqual(plan_job["outputs"]["selected"], "${{ steps.select.outputs.selected }}")
        self.assertEqual(plan_job["outputs"]["publish"], "${{ steps.select.outputs.publish }}")

    def test_partial_reruns_are_refused_before_publication_and_verification(self):
        jobs = self.conn_server()["jobs"]
        publish = self.steps(jobs["publish"])["Require this run attempt's build"]["run"]
        verify = self.steps(jobs["verify"])["Require this run attempt's publication"]["run"]
        for attempts, ok in ((("2", "2", "2"), True), (("1", "2", "2"), False), (("2", "1", "2"), False),
                             (("2", "", "2"), False)):
            plan_attempt, build_attempt, current = attempts
            status, out, summary, _ = run_step(publish, {"PLAN_ATTEMPT": plan_attempt, "CHECKS_ATTEMPT": plan_attempt,
                                                         "VERSION": "1", "VERSION_AARCH64": "1", "BUILD_AARCH64_ATTEMPT": build_attempt,
                                                         "BUILD_ATTEMPT": build_attempt, "GITHUB_RUN_ATTEMPT": current})
            self.assertEqual(status == 0, ok, attempts)
            if not ok:
                self.assertIn("Partial Workflow Rerun Refused", summary)
            status, *_ = run_step(verify, {"BUILD_ATTEMPT": build_attempt, "PUBLISH_ATTEMPT": plan_attempt,
                                           "GITHUB_RUN_ATTEMPT": current})
            self.assertEqual(status == 0, ok, attempts)
        # Protected checks from an earlier attempt never stand in for this one.
        env = {"PLAN_ATTEMPT": "2", "CHECKS_ATTEMPT": "2", "BUILD_ATTEMPT": "2", "GITHUB_RUN_ATTEMPT": "2",
               "BUILD_AARCH64_ATTEMPT": "2", "VERSION": "1", "VERSION_AARCH64": "1"}
        for key in ("CHECKS_ATTEMPT", "BUILD_AARCH64_ATTEMPT", "VERSION_AARCH64"):
            status, *_ = run_step(publish, env | {key:"0"})
            self.assertNotEqual(status, 0)
        # Only this attempt's artifact is downloaded and published.
        download = next(s for s in jobs["publish"]["steps"] if s.get("uses", "").startswith("actions/download-artifact@"))
        self.assertEqual(download["with"]["name"], "conn-server-linux-x86_64-attempt-${{ github.run_attempt }}")
        upload = self.steps(jobs["publish"])["Upload the Linux Conn Server pair to builds-main"]
        self.assertIn("set -euo pipefail", upload["run"])
        self.assertIn('github.py conn-server-publish "$RUNNER_TEMP/conn-server" "$GITHUB_SHA" --sha256 "$SHA256"', upload["run"])
        self.assertEqual(upload["env"]["SHA256"], "${{ needs.build.outputs.sha256 }}")

    def test_conn_server_piped_tee_steps_enable_pipefail(self):
        jobs = self.conn_server()["jobs"]
        piped_steps = []
        for job_name, job in jobs.items():
            for step in job.get("steps", []):
                script = str(step.get("run", ""))
                if "| tee" in script:
                    piped_steps.append((job_name, step.get("name", ""), script))
                    self.assertIn("set -euo pipefail", script, f"{job_name}: {step.get('name')}")
        self.assertTrue(any(job == "publish" and "conn-server-publish" in script for job, _, script in piped_steps))
        # Verify the upload step fails cleanly when conn-server-publish exits non-zero (never masked by tee).
        upload_run = self.steps(jobs["publish"])["Upload the Linux Conn Server pair to builds-main"]["run"]
        with tempfile.TemporaryDirectory() as bin_dir:
            fake_python = Path(bin_dir) / "python3"
            fake_python.write_text("#!/bin/sh\necho 'gh: Bad Content-Length (HTTP 400)' >&2\nexit 1\n")
            fake_python.chmod(0o755)
            status, out, _, logs = run_step(
                upload_run,
                {"PATH": f"{bin_dir}:{os.environ['PATH']}", "RUNNER_TEMP": bin_dir,
                 "GITHUB_SHA": "a" * 40, "SHA256": "b" * 64},
            )
            self.assertNotEqual(status, 0)
            self.assertEqual(out, "")
            self.assertIn("Bad Content-Length", logs)

    def test_verification_downloads_anonymously_and_checks_the_published_digest(self):
        verify = self.conn_server()["jobs"]["verify"]
        steps = self.steps(verify)
        download = steps["Download the published pair anonymously"]["run"]
        self.assertIn("https://github.com/$CONN_SERVER_REPOSITORY/releases/download/builds-main/$name", download)
        self.assertIn("--fail", download)
        self.assertIn('for name in "$archive" "$archive.sha256"', download)
        self.assertEqual(self.conn_server()["env"]["CONN_SERVER_REPOSITORY"], "hardimpactdev/orbit")
        self.assertIn('archive="conn-server-$GITHUB_SHA-linux-x86_64.tar.gz"', download)
        self.assertEqual(download.count("curl"), 1)
        check = steps["Verify the downloaded pair"]
        self.assertIn('tools/release/conn-server-verify.sh "$RUNNER_TEMP/download" "$GITHUB_SHA" "$VERSION" "$SHA256"', check["run"])
        self.assertEqual(check["env"]["SHA256"], "${{ needs.publish.outputs.sha256 }}")
        script = check["run"].split("tools/release/conn-server-verify.sh")[0]
        for published, built, ok in (("a" * 64, "a" * 64, True), ("a" * 64, "b" * 64, False), ("", "", False)):
            status, *_ = run_step(script, {"SHA256": published, "BUILD_SHA256": built})
            self.assertEqual(status == 0, ok)
        checkout = next(s for s in verify["steps"] if s.get("uses", "").startswith("actions/checkout@"))
        self.assertNotIn("sparse-checkout", checkout["with"])
        self.assertEqual(steps["Setup Node"]["with"]["node-version"], load("conn-server-release.yml")["env"]["NODE_VERSION"])

    def test_retention_runs_only_after_verification_with_full_history(self):
        prune = self.conn_server()["jobs"]["prune"]
        steps = self.steps(prune)
        checkout = next(s for s in prune["steps"] if s.get("uses", "").startswith("actions/checkout@"))
        self.assertEqual(checkout["with"]["fetch-depth"], 0)
        self.assertIn('github.py conn-server-prune "$GITHUB_SHA"', steps["Keep the newest 20 complete Conn Server pairs"]["run"])
        self.assertEqual(github.KEEP_BUILDS, 20)

    def test_every_job_reports_the_commit_and_failing_stage(self):
        expected = {"plan": "selection", "checks": "selection (protected checks)", "publish": "upload",
                    "verify": "verification", "prune": "retention"}
        documents = [(self.conn_server()["jobs"], expected), (self.build()["jobs"], {"archive": "build"})]
        for jobs, stages in documents:
            for job, stage in stages.items():
                step = self.steps(jobs[job])["Report the failed stage"]
                self.assertEqual(step["if"], "failure()")
                status, _, summary, out = run_step(step["run"], {"GITHUB_SHA": "a" * 40})
                self.assertEqual(status, 0)
                self.assertIn("a" * 40, summary)
                self.assertIn(stage, summary + out)
                self.assertIn("::error::", out)


if __name__ == "__main__":
    unittest.main()


class ReleasePlanWorkflowTests(unittest.TestCase):
    """Main pushes supplement release planning from builds-main while keeping per-push test planning,
    Apple signing selection, and partial-rerun rejection intact."""

    def setUp(self):
        self.ci = load("ci.yml")
        self.jobs = self.ci["jobs"]
        self.plan_steps = {step.get("id"): step for step in self.jobs["plan"]["steps"] if step.get("id")}
        self.admission_steps = {step.get("id"): step for step in self.jobs["admission"]["steps"] if step.get("id")}

    def test_per_push_test_planning_keeps_the_push_base(self):
        plan_step = self.plan_steps["plan"]
        self.assertEqual(plan_step["env"]["PUSH_BEFORE"], "${{ github.event.before }}")
        self.assertIn("push) base=$PUSH_BEFORE ;;", plan_step["run"])
        outputs = self.jobs["plan"]["outputs"]
        for key in ("selected", "plan_digest", "proved", "tree", "base_tree", "packages"):
            self.assertEqual(outputs[key], f"${{{{ steps.plan.outputs.{key} }}}}", key)

    def test_release_outputs_and_apple_signing_plan_use_push_before(self):
        planned, outputs = self.jobs["plan"]["outputs"], self.jobs["admission"]["outputs"]
        for key in ("releases", "release_packages", "hub_changed", "agent_changed", "dns_changed", "bus_changed", "clean"):
            self.assertEqual(planned[key], f"${{{{ steps.plan.outputs.{key} }}}}", key)
            self.assertEqual(outputs[key], f"${{{{ steps.release_plan.outputs.{key} }}}}", key)
            self.assertEqual(self.admission_steps["release_plan"]["env"]["PLAN_" + key.upper()],
                             f"${{{{ needs.plan.outputs.{key} }}}}", key)
        for apple in (self.plan_steps["apple_signing_plan"], self.admission_steps["agent_signing_plan"]):
            self.assertEqual(apple["env"]["PUSH_BEFORE"], "${{ github.event.before }}")
            self.assertIn('apple_signing_plan.py "$PUSH_BEFORE"', apple["run"])
        # The macOS agent alone follows the admission: it is signed from the build of its own run.
        self.assertNotIn("apple_sign_agent", planned)
        self.assertEqual(outputs["apple_sign_agent"], "${{ steps.agent_signing_plan.outputs.apple_sign_agent }}")
        self.assertEqual(self.admission_steps["agent_signing_plan"]["env"]["SUPPLEMENT_AGENT_BASE"],
                         "${{ steps.release_plan.outputs.supplement_agent_base }}")
        # What to build is decided after the wait, from what builds-main holds by then, and only once admitted.
        order = [step.get("id") for step in self.jobs["admission"]["steps"]]
        self.assertLess(order.index("admit"), order.index("release_plan"))
        self.assertLess(order.index("release_plan"), order.index("agent_signing_plan"))
        for name in ("release_plan", "agent_signing_plan"):
            self.assertEqual(self.admission_steps[name]["if"], "steps.admit.outputs.decision == 'admitted'")

    def test_admission_waits_without_cancelling_anything(self):
        job = self.jobs["admission"]
        # Write for the lock asset alone. Only main's own code runs here, and no planner sees the token.
        self.assertEqual(job["permissions"], {"contents": "write", "actions": "read", "checks": "read"})
        self.assertNotIn("concurrency", job)
        # Each push keeps its own group, so no newer push replaces a waiting one behind the admission's back.
        self.assertIn("github.run_id", self.ci["concurrency"]["group"])
        self.assertEqual(self.ci["concurrency"]["cancel-in-progress"], "${{ github.event_name == 'pull_request' }}")
        sys.path.insert(0, str(ROOT / "tools"))
        self.addCleanup(sys.path.remove, str(ROOT / "tools"))
        import main_deploy_ready
        self.assertEqual(job["name"], main_deploy_ready.ADMISSION_JOB)
        self.assertLess(main_deploy_ready.ADMISSION_WAIT_SECONDS + 10 * 60, job["timeout-minutes"] * 60)
        self.assertLess(job["timeout-minutes"], 360)  # GitHub ends a hosted job then.
        built = max(self.jobs[name]["timeout-minutes"] for name in gate.RELEASE_JOBS if name != "publish")
        self.assertGreater(main_deploy_ready.ADMISSION_WAIT_SECONDS,
                           (built + self.jobs["publish"]["timeout-minutes"]) * 60)
        for event, ref, publish in product(("push", "pull_request", "merge_group"), ("refs/heads/main", "refs/heads/topic"),
                                           ("true", "false")):
            context = {"github.event_name": event, "github.ref": ref, "needs.plan.result": "success",
                       "needs.plan.outputs.publish": publish}
            self.assertEqual(bool(eval_github_expression(job["if"], context)),
                             (event, ref, publish) == ("push", "refs/heads/main", "true"))

    def test_a_batch_that_verifies_clean_records_every_one_of_its_merges(self):
        """Merge queue batches of two and more, from the plan job's own shallow checkout. Whether the push verifies
        clean, or is superseded later, changes nothing: each merge has its own entry, oldest first."""
        import other_runtimes
        steps = self.jobs["plan"]["steps"]
        ids = [step.get("id") or step.get("name") for step in steps]
        history = steps[ids.index("Fetch the history of the push")]
        self.assertLess(ids.index("plan"), ids.index("Fetch the history of the push"))
        self.assertLess(ids.index("Fetch the history of the push"), ids.index("push_commits"))
        self.assertEqual(history["if"], self.plan_steps["push_commits"]["if"])
        record = self.jobs["linux-deploy-ready"]["steps"][0]
        self.assertNotIn("admission", str(record))
        for size in (1, 2, 8):
            with self.subTest(size=size), tempfile.TemporaryDirectory() as folder:
                origin, clone = Path(folder) / "origin", Path(folder) / "clone"

                def git(*args, cwd=origin):
                    return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.test",
                                           "-c", "protocol.file.allow=always", *args], cwd=cwd, check=True,
                                          capture_output=True, text=True).stdout.strip()
                origin.mkdir()
                git("init", "-q", "-b", "main")
                merges = []
                for number in range(size + 3):
                    # As a merge queue lands a pull request: a merge whose first parent is main.
                    git("checkout", "-q", "-B", "topic")
                    (origin / f"orbit-{number}").write_text("x")
                    git("add", "-A")
                    git("commit", "-q", "-m", "change")
                    if merges:
                        git("checkout", "-q", "main")
                        git("merge", "-q", "--no-ff", "-m", "merge", "topic")
                    else:
                        git("checkout", "-q", "-B", "main")
                    merges.append(git("rev-parse", "HEAD"))
                base, batch, head = merges[-size - 1], merges[-size:], merges[-1]
                # The checkout, and what "Plan affected surfaces" fetches when the base is not in it.
                git("clone", "-q", "--depth=2", f"file://{origin}", str(clone), cwd=folder)
                if size > 1:
                    git("fetch", "-q", "--no-tags", "--depth=1", "origin", base, cwd=clone)

                def entries():
                    planned = lambda checkout, paths, parent: sorted(paths)
                    with (mock.patch.object(other_runtimes.plan, "releases_only", side_effect=planned),
                          mock.patch.object(other_runtimes, "other_runtimes", return_value=[]),
                          contextlib.redirect_stderr(io.StringIO())):
                        return other_runtimes.push_commits(clone, base, [])
                if size > 1:
                    self.assertEqual([entry["sha"] for entry in entries()], [head], "the checkout alone is enough")
                status, _, _, log = run_step(history["run"], {
                    "PUSH_BEFORE": base, "GITHUB_SHA": head, "GH_TOKEN": "synthetic", "GITHUB_SERVER_URL": "https://github.com",
                    "GIT_ALLOW_PROTOCOL": "file"}, cwd=clone)
                self.assertEqual(status, 0, log)
                found = entries()
                self.assertEqual(found, [{"sha": sha, "releases": [f"orbit-{len(merges) - size + index}"], "other_runtimes": []}
                                         for index, sha in enumerate(batch)])
                # What the Hub reads: the base it knows, and exactly the commits since, up to the one that carries it.
                status, _, _, log = run_step(record["run"], {"BASE": base, "COMMITS": json.dumps(found), "GITHUB_SHA": head})
                self.assertEqual(status, 0, log)
                plan = json.loads(log.split("::notice title=Linux release plan::", 1)[1])
                self.assertEqual((plan["base"], [commit["sha"] for commit in plan["commits"]]), (base, batch))
        # A push without a base has no history to fetch, as before.
        self.assertEqual(run_step(history["run"], {"PUSH_BEFORE": "0" * 40, "GITHUB_SHA": "a" * 40, "GH_TOKEN": "x"})[0], 0)

    def test_a_tree_proof_never_reaches_what_is_built(self):
        """It says that checks passed on the same tree. No job that decides, makes or publishes a build reads it."""
        for name in ("admission", *gate.RELEASE_JOBS):
            self.assertNotIn("proved", json.dumps(self.jobs[name]), name)
        ready = (ROOT / "tools/main_deploy_ready.py").read_text()
        for word in ("proved(", "proof_name", "PROVED", "ci-tree"):
            self.assertNotIn(word, ready)

    def test_the_agent_signing_plan_passes_on_only_the_agent(self):
        script = self.admission_steps["agent_signing_plan"]["run"]
        env = {"PUSH_BEFORE": "b" * 40, "SUPPLEMENT_AGENT_BASE": "a" * 40, "GITHUB_REPOSITORY": "hardimpactdev/orbit"}
        stub = ('python3() { [ "$*" = "tools/ci-plan/apple_signing_plan.py $PUSH_BEFORE --supplement-agent-base '
                '$SUPPLEMENT_AGENT_BASE" ] && printf "apple_sign_conn=true\\napple_sign_agent=true\\n"; }\nexport -f python3\n')
        for change, expected in (({}, "apple_sign_agent=true\n"), ({"PUSH_BEFORE": "0" * 40}, ""),
                                 ({"GITHUB_REPOSITORY": "fork/orbit"}, "")):
            with self.subTest(change=change), tempfile.TemporaryDirectory() as folder:
                status, outputs, _, log = run_step(stub + script, env | change | {"RUNNER_TEMP": folder}, cwd=ROOT)
                self.assertEqual((status, outputs), (0, expected), log)

    def test_release_plan_copies_the_push_plan_outside_canonical_main_push(self):
        script = self.admission_steps["release_plan"]["run"]
        env = {"PUSH_BEFORE": "b" * 40,
               "PLAN_RELEASES": '["orbit-agent"]', "PLAN_RELEASE_PACKAGES": '{"orbit-agent":"orbit-agent"}',
               "PLAN_HUB_CHANGED": "false",
               "PLAN_AGENT_CHANGED": "true", "PLAN_DNS_CHANGED": "false", "PLAN_BUS_CHANGED": "false",
               "PLAN_CLEAN": "true"}
        status, outputs, _, log = run_step(script, env)
        self.assertEqual(status, 0, log)
        self.assertEqual(outputs, 'releases=["orbit-agent"]\nrelease_packages={"orbit-agent":"orbit-agent"}\n'
                                  'hub_changed=false\n'
                                  'agent_changed=true\ndns_changed=false\nbus_changed=false\nsupplement_agent_base=\n'
                                  'clean=true\n')

    def test_canonical_main_push_supplements_from_builds_main(self):
        script = self.admission_steps["release_plan"]["run"]
        env = {
            "PUSH_BEFORE": "b" * 40,
            "GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/heads/main",
            "GITHUB_REPOSITORY": "hardimpactdev/orbit", "GITHUB_SHA": "c" * 40,
            "GITHUB_SERVER_URL": "https://github.com", "GH_TOKEN": "tok",
            "PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}",
            "PLAN_HUB_CHANGED": "false", "PLAN_AGENT_CHANGED": "false", "PLAN_DNS_CHANGED": "false",
            "PLAN_BUS_CHANGED": "false", "PLAN_CLEAN": "false",
        }
        expected = (
            'releases=["orbit-agent"]\nrelease_packages={"orbit-agent":"orbit-agent"}\n'
            'hub_changed=false\nagent_changed=true\ndns_changed=false\nbus_changed=false\n'
            f'supplement_agent_base={"a" * 40}\nclean=false\n'
        )
        stubs = (
            'git() { return 0; }\n'
            'python3() { [ "$1" = "tools/main_deploy_ready.py" ] && [ "$2" = "--supplement-plan" ] && printf "%s" "$SUPP"; }\n'
        )
        # image-cargo.sh is a process of its own, so it needs the stub exported.
        with tempfile.TemporaryDirectory() as folder:
            status, outputs, _, log = run_step(stubs + "export -f python3\n" + script,
                                               env | {"SUPP": expected, "RUNNER_TEMP": folder}, cwd=ROOT)
        self.assertEqual(status, 0, log)
        self.assertEqual(outputs, expected)

    def test_producer_gates_read_the_release_outputs(self):
        self.assertIn("needs.admission.outputs.agent_changed == 'true'", self.jobs["release-agent-linux-aarch64"]["if"])
        self.assertIn("needs.admission.outputs.agent_changed == 'true'", self.jobs["release-agent-darwin"]["if"])
        self.assertIn("needs.admission.outputs.dns_changed == 'true'", self.jobs["release-binaries"]["if"])
        signing = self.jobs["apple-signing-inputs"]["with"]
        self.assertEqual(signing["agent_build_sha256"], "${{ needs.release-agent-darwin.outputs.sha256 || '' }}")
        self.assertEqual(self.jobs["release-agent-darwin"]["outputs"]["sha256"], "${{ steps.build.outputs.sha256 }}")
        inputs = load("apple-signing-inputs.yml")["on"]["workflow_call"]["inputs"]
        self.assertIn("agent_build_sha256", inputs)

    def test_partial_rerun_rejection_is_preserved(self):
        guard = next(step for step in self.jobs["publish"]["steps"]
                     if step.get("name") == "Require same run attempt for release artifacts")
        self.assertIn("Partial workflow rerun refused in Publish main builds", guard["run"])
        status, *_ = run_step(guard["run"], {"BINARIES_ATTEMPT": "1", "LINUX_ARM64_ATTEMPT": "1",
                                            "DARWIN_ATTEMPT": "1", "AGENT_CHANGED": "true",
                                            "GITHUB_RUN_ATTEMPT": "2"})
        self.assertEqual(status, 1)

    def test_conn_server_linux_selects_from_push_before(self):
        conn_server = load("conn-server-linux.yml")
        select = next(step for step in conn_server["jobs"]["plan"]["steps"] if step.get("id") == "select")
        self.assertEqual(select["env"]["PUSH_BEFORE"], "${{ github.event.before }}")
        self.assertNotIn("PROMOTED_SHA256", select["env"])
        self.assertIn('conn_server.py select "$base"', select["run"])
