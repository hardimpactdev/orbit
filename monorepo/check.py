#!/usr/bin/env python3
"""Practical check entry points for the Orbit + Conn monorepo.

    python3 monorepo/check.py plan  [--diff A..B | --since A | --paths P... | --worktree]   # which checks a change needs
    python3 monorepo/check.py run   [--diff A..B | --since A | --paths P... | --worktree] [--report out.json]
                                    # either with --task-check: monorepo/task-check.sh's profile (TASK_CHECK_DEFERRED;
                                    # on a Mac only local steps, MAC_TASK_CHECK_GROUPS and _STEPS)
    python3 monorepo/check.py workspaces      # `cargo metadata --locked` in every Cargo workspace, lockfiles unchanged
    python3 monorepo/check.py verify-import   # the Conn snapshot, its Orbit parent and the history's roots, offline
    python3 monorepo/check.py api-drift [--catalogue F]   # conn-hub-api's operations and pin against Orbit's
                                              # docs/openapi.json, then the Hub inventory's counts (F: the router export)
    python3 monorepo/check.py prose P...      # links in exempt standalone prose and AGENTS.md files, and the latter's size
                                              # (what a prose-only change runs)
    python3 monorepo/check.py typescript      # contracts/typescript/check.sh with its pinned Bun and Node 24

`--since A` is the commits since A plus uncommitted changes (staged, unstaged and untracked); no selector is `--since`
the merge base with `main`.
`run` exits 0 when every check passed, 1 when an executed check failed and 2 on a setup, infrastructure or
usage failure, a step's setup exit included (step_failure_class); a check failure wins when both occur.
`--report` is written in every case, early failures included.

Each product keeps its own workspaces, toolchains and commands. The selection comes from
tools/ci-plan, the planner CI uses, so a local plan and CI's plan never disagree; this file turns
it into local steps and runs them.
Steps that need macOS are listed as skipped on Linux and never claimed. Cargo steps run one at a time,
with the host's CARGO_BUILD_JOBS; on Linux, Orbit's go through dev/cargo.sh as AGENTS.md requires, and on a Mac
they use the native cargo.
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import math
import os
import platform
import posixpath
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import textwrap
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path
from threading import Event

if __name__ == "__main__":
    def _uncaught(kind, value, traceback):
        # An uncaught error (an import or a module-level read included) is a setup failure, exit 2, never
        # Python's default 1, which the exit-code contract reserves for a failed check.
        sys.__excepthook__(kind, value, traceback)
        sys.stdout.flush()
        sys.stderr.flush()
        os._exit(2)
    sys.excepthook = _uncaught

ROOT = Path(__file__).resolve().parent.parent
IMPORT = json.loads((ROOT / "monorepo/import.json").read_text())
IS_MAC = platform.system() == "Darwin"
IS_LINUX = platform.system() == "Linux"
# Orbit's compiling cargo: dev/cargo.sh on Linux build hosts (AGENTS.md: Beast and Shark, flock build slots),
# native cargo elsewhere (a Mac runs Orbit's checks natively), with the root rust-toolchain.toml either way.
# The group of the steps no selection skips. They are no evidence that the selected checks ran.
ALWAYS = "every-change"


def orbit_cargo() -> tuple[str, ...]:
    return ("dev/cargo.sh",) if IS_LINUX else ("cargo",)


sys.path.insert(0, str(ROOT / "tools/ci-plan"))
import plan as ci_plan  # noqa: E402
import surfaces  # noqa: E402

REMOTE_CONTROL = surfaces.REMOTE_CONTROL.rstrip("/")
LIVE_BUS_LABEL = "realtime tests with a real orbit-bus"
LIVE_NATS_ARGS = ("live_nats_", "--", "--ignored", "--test-threads=4")
WORKSPACE_DIRS = [ws.dir for ws in surfaces.CONN_WORKSPACES] + [".", REMOTE_CONTROL]
# Lockfiles that must not change during a check run (the fixture lockfile included).
LOCKFILES = [f"{d}/Cargo.lock".removeprefix("./") for d in WORKSPACE_DIRS] + [
    "crates/proto/tests/fixtures/dependencies/Cargo.lock",
]


@dataclass
class Step:
    group: str
    label: str
    cwd: str
    argv: list[str]
    env: dict[str, str] = field(default_factory=dict)
    needs: str = ""  # "macos" when the step cannot run here
    # Why `needs` can hold: "platform" (another OS or machine) and "live" (a running service) make a
    # step inapplicable here; anything else is a missing tool, which `run --strict` fails.
    kind: str = "tool"
    # What `run --strict` runs instead, when hosted CI runs a stricter form than the interactive one.
    strict_argv: list[str] = field(default_factory=list)
    # Why the step is not run here although it applies (--task-check): reported as skipped, never as passed.
    deferred: str = ""


def git(*args: str) -> str:
    # Decode bytes without universal newline translation so carriage returns in names survive.
    return subprocess.run(["git", "-C", str(ROOT), *args], check=True, capture_output=True).stdout.decode()


# ---------------------------------------------------------------- changed paths


def changed_paths(args: argparse.Namespace) -> list[str]:
    if args.paths:
        return sorted(set(args.paths))

    def names(*argv: str) -> set[str]:
        return set(git(*argv).split("\0")) - {""}

    diff = ("diff", "--name-only", "--no-renames", "-z")
    if args.diff:
        base, _, head = args.diff.partition("..")
        head = head or "HEAD"
        return sorted(names(*diff, base, head, "--"))
    base = args.since or ("HEAD" if args.worktree else git("merge-base", "HEAD", "main").strip())
    untracked = names("ls-files", "--others", "--exclude-standard", "-z")
    if report := getattr(args, "report", None):
        # The run's own report is no change to check.
        untracked.discard(os.path.relpath(os.path.realpath(report), ROOT))
    # Each layer on its own: a net diff against the base drops a commit or staged edit that a later layer reverts.
    return sorted(names(*diff, base, "HEAD", "--") | names(*diff, "--cached", "--") | names(*diff, "--") | untracked)


# ---------------------------------------------------------------- selection
#
# Which checks a change needs is decided in one place, tools/ci-plan (surfaces.py for both
# products, plan.py for Orbit's packages), the same code CI's plan job runs. This file only turns
# that selection into local steps and runs them.

def panel_dirs() -> list[str]:
    return surfaces.panel_folders(ROOT)


def pinned_bun(panel: str) -> str:
    m = re.search(r'"packageManager":\s*"bun@([^"]+)"', (ROOT / "conn" / panel / "package.json").read_text())
    return m.group(1) if m else ""


def panel_steps(panels: list[str]) -> list[Step]:
    bun = os.environ.get("CONN_BUN", "bun")
    # Package scripts call `bun` by name (`"test": "bun test"`), so the pinned binary leads PATH too.
    env = {}
    if os.sep in bun:
        env["PATH"] = f"{Path(bun).parent}{os.pathsep}{os.environ.get('PATH', '')}"
    steps = []
    for panel in panels:
        cwd = f"conn/{panel}"
        scripts = json.loads((ROOT / cwd / "package.json").read_text()).get("scripts", {})
        pin = pinned_bun(panel)
        # The starter is a template and pins no Bun; every hosted panel does.
        if pin:
            steps.append(Step("conn-panels", f"{panel}: bun {pin}", cwd, [sys.executable, "-I", str(ROOT / "monorepo/check.py"), "bun-version", pin], env))
        steps.append(Step("conn-panels", f"{panel}: install", cwd, [bun, "install", "--frozen-lockfile"], env))
        for script in ("typecheck", "test", "build"):
            if script in scripts:
                steps.append(Step("conn-panels", f"{panel}: {script}", cwd, [bun, "run", script], env))
    return steps


TYPESCRIPT = "contracts/typescript"
# The lane's Bun: the panels lane installs this pin (conn-checks.yml `bun-version-file`), and the
# TypeScript contract runs there. A pin of its own, once it declares one, must be the same Bun.
LANE_BUN = "apps/gpui/panels/linked-items"


def typescript_bun_pin() -> str:
    m = re.search(r'"packageManager":\s*"bun@([^"]+)"', (ROOT / TYPESCRIPT / "package.json").read_text())
    return m.group(1) if m else pinned_bun(LANE_BUN)


def typescript_steps() -> list[Step]:
    """contracts/typescript/check.sh offline, after a frozen install with the pinned Bun on Node 24."""
    bun = os.environ.get("CONN_BUN", "bun")
    env = {"PATH": f"{Path(bun).parent}{os.pathsep}{os.environ.get('PATH', '')}"} if os.sep in bun else {}
    node = shutil.which("node")
    major = subprocess.run([node, "-p", "process.versions.node.split('.')[0]"], capture_output=True,
                           text=True).stdout.strip() if node else ""
    pin = typescript_bun_pin()
    lane = pinned_bun(LANE_BUN)
    check = [sys.executable, "-I", str(ROOT / "monorepo/check.py")]
    return [
        # One Bun in the lane: a package pin that differs from the lane's fails here, not later.
        Step("contracts-typescript", f"bun {pin} (lane {lane})", TYPESCRIPT, [*check, "bun-version", pin, lane], env),
        Step("contracts-typescript", "node 24", TYPESCRIPT, ["node", "--version"], env,
             "" if major == "24" else f"node 24 (found {major or 'none'})"),
        Step("contracts-typescript", "install", TYPESCRIPT, [bun, "install", "--frozen-lockfile"], env),
        Step("contracts-typescript", "check.sh (export current, tsc, runtime, negatives)", TYPESCRIPT, ["sh", "check.sh"], env),
    ]


_ROOT_GRAPHS = None
_ROOT_WORKSPACE = None


def _root_graphs():
    global _ROOT_GRAPHS
    if _ROOT_GRAPHS is None:
        _ROOT_GRAPHS = surfaces.load_graphs(ROOT)
    return _ROOT_GRAPHS


def _root_workspace():
    global _ROOT_WORKSPACE
    if _ROOT_WORKSPACE is None:
        _ROOT_WORKSPACE = ci_plan.metadata(ROOT)
    return _ROOT_WORKSPACE


def selection(paths: list[str], *, graphs=None, workspace=None):
    sel = surfaces.select(set(paths), ROOT, graphs if graphs is not None else _root_graphs)
    if not sel.orbit_paths and not sel.full:
        return ci_plan.Plan([], [], [], False, False), sel
    orbit = ci_plan.plan(workspace if workspace is not None else _root_workspace(),
                         None, sel.orbit_paths, bool(sel.full))
    return orbit, sel


def linux_gnu_rustflags_var() -> str | None:
    machine = platform.machine().lower()
    if machine == "x86_64":
        return "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"
    if machine in ("aarch64", "arm64"):
        return "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS"
    return None


def conn_cargo_env() -> dict[str, str]:
    env = {"CARGO_INCREMENTAL": "0"}
    if IS_LINUX:
        mold, ld = shutil.which("mold"), shutil.which("ld.mold")
        if mold and ld:
            suffix = "-C link-arg=-fuse-ld=mold"
            if Path(mold).parent == Path(ld).parent:
                suffix += f" -C link-arg=-B{Path(mold).parent}"
            inherited = os.environ.get("RUSTFLAGS", "")
            if inherited:
                if "-fuse-ld=" not in inherited:
                    env["RUSTFLAGS"] = f"{inherited} {suffix}"
            else:
                target_var = linux_gnu_rustflags_var()
                if target_var:
                    existing = os.environ.get(target_var, "")
                    if "-fuse-ld=" not in existing:
                        env[target_var] = f"{existing} {suffix}".strip()
                else:
                    env["RUSTFLAGS"] = suffix
    return env


def package_args(packages: list[str]) -> list[str]:
    return [arg for name in packages for arg in ("-p", name)]


def orbit_tests(packages: list[str], doctests: list[str], workspace=None) -> list[Step]:
    """Ordinary Linux tests, with the same package and doctest selection as CI."""
    cargo = orbit_cargo()
    selected = package_args(packages)
    env = {"CARGO_INCREMENTAL": "0"}
    if shutil.which("cargo-nextest"):
        # Cargo's build job limit doesn't bound nextest's child processes in an 8 GiB Instance.
        argv = [*cargo, "nextest", "run", "--locked", "--profile", "ci", "--test-threads", "4", "--no-tests=pass", *selected]
        if ci_plan.PROOF in packages:
            argv.append("--ignore-default-filter")  # The ci profile normally excludes the proof crate.
    else:
        # --lib errors on binary-only selections such as orbit-hub.
        ws = workspace if workspace is not None else _root_workspace()
        has_lib = any("lib" in target["kind"] for pk, (name, _) in ws.members.items() if name in packages
                      for target in ws.packages[pk]["targets"])
        argv = [*cargo, "test", "--locked", *selected, *(["--lib"] if has_lib else []), "--bins", "--tests"]
    steps = [Step("orbit", "test", ".", argv, env, kind="platform")]
    if doctests:
        steps.append(Step("orbit", "doctests", ".", [*cargo, "test", "--locked", "--doc", *package_args(doctests)], env))
    return steps


def cargo_group(group: str, cwd: str, packages: list[str] | None, linux: bool, cargo=("cargo",), lint=("--all-targets",),
                *, doctests=None, workspace=None) -> list[Step]:
    """fmt, clippy and test for a workspace; None selects the whole workspace, [] its default members."""
    env = conn_cargo_env() if group.startswith("conn-") else {"CARGO_INCREMENTAL": "0"}
    needs = "" if linux or IS_MAC else "macos"
    sel = ["--workspace"] if packages is None else package_args(packages)
    steps = [
        Step(group, "fmt", cwd, ["cargo", "fmt", "--all", "--", "--check"], env),
        Step(group, "clippy", cwd, [*cargo, "clippy", "--locked", *sel, *lint, "--", "-D", "warnings"], env, needs, "platform"),
    ]
    if IS_LINUX and doctests is not None:
        steps += orbit_tests(packages, doctests, workspace)
    else:
        steps.append(Step(group, "test", cwd, [*cargo, "test", "--locked", *sel], env, needs, "platform"))
    return steps


def release_tools_step() -> Step:
    tests = sorted(p.name for p in (ROOT / "conn/apps/server/tools/release").glob("*.test.mjs"))
    return Step("conn-server-release-tools", "release tools", "conn/apps/server",
                ["node", "--test", *(f"tools/release/{t}" for t in tests)],
                needs="" if tests else "release-tool tests in conn/apps/server/tools/release")


def always_steps() -> list[Step]:
    """What CI's lint job runs on every change, whatever its paths select. The naming audit reads every tracked file."""
    return [
        Step(ALWAYS, "naming audit unit tests", ".", [sys.executable, "-m", "unittest", "contracts/test_check_naming_audit.py"]),
        Step(ALWAYS, "naming audit", ".", [sys.executable, "-I", "contracts/check_naming_audit.py"]),
    ]


# The publisher of builds-main, and the Hub code that selects a release from it.
RELEASE_SELECTION = (".github/workflows/ci.yml", "tools/ci-plan/github.py", "tools/main_deploy_ready.py",
                     "tools/test_main_deploy_ready.py", "crates/hub-projects/src/github/release")
# What a deployment takes from builds-main, which CI's readiness check has to agree with.
DEPLOYMENT_SELECTION = ("tools/main_deploy_ready.py", "crates/agent/src/executor/instance/fleet/published",
                        "crates/agent/src/executor/instance/fleet/runtime.rs")
DEPLOYMENT_SELECTION_TEST = "a_deployment_takes_the_newest_whole_pair_or_none_as_readiness_expects"


def plan(paths: list[str], *, graphs=None, workspace=None) -> tuple[list[Step], dict]:
    orbit, sel = selection(paths, graphs=graphs, workspace=workspace)
    steps: list[Step] = []
    if orbit.packages:
        steps += cargo_group("orbit", ".", orbit.packages, True, orbit_cargo(), ("--tests",),
                             doctests=orbit.doctests, workspace=workspace)
        nats = orbit.outputs()["nats_packages"].split()
        if nats:
            # Keep Cargo's feature unification across both runs so the live filter reuses test binaries.
            live_packages = dict.fromkeys([*orbit.packages, *nats])
            live_args = [arg for package in live_packages for arg in ("-p", package)]
            steps.append(Step("orbit", "live NATS tests", ".",
                              [*orbit_cargo(), "test", "--locked", *live_args, *LIVE_NATS_ARGS],
                              needs="" if os.environ.get("ORBIT_TEST_NATS_SERVER") else "nats-server (ORBIT_TEST_NATS_SERVER)",
                              kind="live"))
        if "orbit-agent" in orbit.packages:
            steps.append(Step("orbit", "macOS agent tests", ".", ["cargo", "test", "--locked", "--package", "orbit-agent", "--bin", "orbit-agent", "macos::"], needs="" if IS_MAC else "macos", kind="platform"))
    if orbit.nightly:
        # Match CI's offline checks for the feature-gated Core YAML binary.
        nightly = ["-p", "orbit-core-yaml", "--features", "nightly", "--bin", "core-yaml-nightly"]
        steps += [
            Step("orbit-core-yaml-nightly", "clippy", ".", [*orbit_cargo(), "clippy", "--locked", *nightly, "--tests", "--", "-D", "warnings"], {"CARGO_INCREMENTAL": "0"}),
            Step("orbit-core-yaml-nightly", "test", ".", [*orbit_cargo(), "test", "--locked", *nightly], {"CARGO_INCREMENTAL": "0"}),
        ]
    if sel.macos_ipc:
        # CI's macos-ipc.yml: the same script, on a Mac with Swift.
        swift = "" if IS_MAC and shutil.which("swift") else "macos and Swift"
        steps.append(Step("orbit-macos", "OrbitCore IPC tests and onboarding state", ".", ["apps/macos/scripts/test-ipc.sh"],
                          needs=swift, kind="platform"))
    if sel.remote_control:
        steps += cargo_group("remote-control", REMOTE_CONTROL, [], True, lint=("--tests",))
    if sel.screen_helper:
        package = surfaces.SCREEN_HELPER
        steps.append(Step("remote-control", f"Swift tests {package}", ".",
                          ["swift", "test", "--package-path", package], needs="" if IS_MAC else "macos", kind="platform"))
    if sel.static_php:
        # CI's tooling step; static-php.yml builds, proves and publishes on main.
        steps += [
            Step("static-php", "pins name their definition", ".", [sys.executable, "-I", "tools/static-php/build.py", "verify-pins"]),
            Step("static-php", "build and proof script tests", ".", [sys.executable, "-m", "unittest", "discover", "-s", "tools/static-php", "-p", "test_*.py"]),
        ]
    if sel.provider_proofs:
        # CI's tooling step. The checks themselves need vendor archives and run by hand (audit-ai-cli-providers).
        steps += [Step("provider-proofs", f"{name} unit tests", ".",
                       [sys.executable, "-m", "unittest", "discover", "-s", f"tools/provider-proofs/{name}"])
                  for name in PROVIDER_PROOF_SUITES]
    if sel.proofs_offline:
        # CI's tooling step. The live proofs need Incus (proofs/run.ts) and never run here.
        steps.append(Step("proofs", "offline proof tests", ".", ["bun", "test", "./proofs/offline/"],
                          needs="" if shutil.which("bun") else "bun"))
        steps.append(Step("proofs", "proof fixture tests", ".", [sys.executable, "-m", "unittest", "discover", "-s", "proofs/offline"]))
    if orbit.docs:
        steps += [
            Step("orbit-docs", "flows data current", ".", ["python3", "docs/flows/build.py", "--check"]),
            Step("orbit-docs", "flows check", ".", ["python3", "docs/flows/check.py"]),
            Step("orbit-docs", "flows unit tests", ".", ["python3", "-m", "unittest", "discover", "-s", "docs/flows"]),
            Step("orbit-docs", "flow renderer test", ".", ["node", "--test", "docs/flows/render_test.mjs",
                                                           "tools/sequence-diagram/test/conn-site.test.mjs"]),
        ]
    if sel.core:
        steps += cargo_group("conn-core", "conn", None if "" in sel.core else sorted(sel.core), True)
        if sel.core & {"", "conn-orbit"}:
            # Its `live_bus_*` tests need an orbit-bus of this tree, which no Conn crate may depend on. No CI job runs
            # them, so --task-check never defers this step.
            steps.append(Step("conn-core", LIVE_BUS_LABEL, ".", ["conn/crates/conn-orbit/tests/live-bus.sh"],
                              conn_cargo_env(), needs="" if IS_LINUX else "linux (orbit-bus, dev/cargo.sh)", kind="platform"))
    if sel.gpui:
        steps += cargo_group("conn-desktop", "conn/apps/gpui", None, False)
    if sel.server:
        # The groups CI runs (conn-server-checks.yml): fmt, clippy, tests, decode-check,
        # hub-api --check, cargo-deny, the sealed runner; then the release-build flows.
        for group in ("rust", "flows"):
            env = conn_cargo_env()
            if group == "rust":
                env["CONN_SERVER_PACKAGES"] = sel.conn_jobs()["conn_server_packages"]
            steps.append(Step("conn-server", f"tools/check.sh --group {group}", "conn/apps/server",
                              ["tools/check.sh", "--group", group], env))
    if sel.release_tools and not sel.server:
        # Conn Server's release tools without the server checks (whose check.sh --group rust runs this
        # suite): CI's tooling step, the same files.
        steps.append(release_tools_step())
    if sel.server_release:
        # The production x86_64 Linux binary: Linux only by design; on Linux it needs musl-gcc.
        if IS_LINUX:
            steps.append(Step("conn-server", "musl release build", "conn/apps/server", ["cargo", "build-musl-release"],
                              {"CC_x86_64_unknown_linux_musl": "musl-gcc"}, "" if shutil.which("musl-gcc") else "musl-gcc"))
        else:
            steps.append(Step("conn-server", "musl release build", "conn/apps/server", ["cargo", "build-musl-release"],
                              needs="linux (x86_64 musl production build)", kind="platform"))
    if sel.hub_api:
        steps += [
            Step("api-contract", "operations against docs/openapi.json", ".", [sys.executable, "-I", str(ROOT / "monorepo/check.py"), "api-drift"]),
            # Linux only, as CI runs it (conn-checks.yml `api` on ubuntu): dev/cargo.sh, GNU sed -i, sha256sum.
            Step("api-contract", "contracts/check-hub-api.sh (served document to generated client)", ".",
                 ["contracts/check-hub-api.sh"], {"CARGO_INCREMENTAL": "0"},
                 "" if IS_LINUX else "linux (contracts/check-hub-api.sh, as CI's api job)", "platform"),
        ]
    if sel.contracts:
        steps += cargo_group("contracts", "contracts", None, True)
        steps += [
            Step("contracts", "fetch (check-shape.sh is offline)", "contracts", ["cargo", "fetch", "--locked"]),
            Step("contracts", "exporter shape proofs (hub-openapi/check-shape.sh)", "contracts",
                 ["hub-openapi/check-shape.sh"], {} if IS_LINUX else {"CHECK_SHAPE_CARGO": "cargo"}),
            Step("contracts", "boundary check unit tests", ".", [sys.executable, "-m", "unittest", "contracts/test_check_boundaries.py"]),
            Step("contracts", "Cargo dependency boundaries", ".", [sys.executable, "-I", "contracts/check_boundaries.py"]),
        ]
    if sel.typescript:
        steps += typescript_steps()
    if sel.decode_check:
        steps.append(Step("conn-decode-check", "decode-check", "conn/apps/server",
                          ["cargo", "test", "--locked", "--manifest-path", "fixtures/decode-check/Cargo.toml"], conn_cargo_env()))
    if sel.panels:
        steps += panel_steps(sorted(sel.panels))
    if sel.panel_starter:
        steps += panel_steps(["tools/panel-starter"])
    if sel.overlay:
        # Interactively the suite skips without a browser. `run --strict`, like CI, runs it through the
        # required runner, which fails on no browser or WebSocket, zero cases or any skipped case.
        steps += [
            Step("conn-desktop-node", "overlay runner regression tests", "conn/apps/gpui",
                 ["node", "--test", "crates/conn-panel-browser/src/overlay_browser_runner.test.mjs"]),
            Step("conn-desktop-node", "annotation overlay browser test", "conn/apps/gpui",
                 ["node", "--test", "crates/conn-panel-browser/src/browser_annotation_overlay.test.mjs"],
                 strict_argv=["crates/conn-panel-browser/run-overlay-browser-tests.sh", overlay_browser()]),
        ]
    if sel.conn_docs:
        steps += [
            Step("conn-docs", "flows data current", "conn", ["python3", "docs/flows/build.py", "--check"]),
            Step("conn-docs", "shared renderer copy current", ".", ["node", "tools/sequence-diagram/build.mjs", "--check"]),
            Step("conn-docs", "site adapter test", ".", ["node", "--test", "tools/sequence-diagram/test/conn-site.test.mjs"]),
        ]
    if sel.ios:
        # The same steps as .github/workflows/conn-ios-checks.yml (self-contained, no DesignKit).
        mac = "" if IS_MAC and shutil.which("xcodebuild") else "macos and Xcode"
        steps += [
            Step("conn-ios", "iOS script tests", "conn", [sys.executable, "-I", "-m", "unittest", "discover", "-s", "apps/ios/scripts", "-p", "test_*.py"]),
            Step("conn-ios", "project references", "conn", [sys.executable, "-I", "apps/ios/scripts/check_project.py"]),
            Step("conn-ios", "UniFFI bindings current", "conn", ["apps/ios/scripts/ios-bindings.sh", "--check"], conn_cargo_env()),
            Step("conn-ios", "ConnCore.xcframework", "conn", ["apps/ios/scripts/build-core.sh"], needs=mac, kind="platform"),
        ]
    if sel.hub_inventory:
        # CI's tooling step: the static inventory, the caller scan and the gate scripts' test names. No
        # build and no catalogue; the API steps above join the real router's.
        steps += [
            Step("hub-inventory", "callers", ".", [sys.executable, "-I", "contracts/hub-inventory/callers.py", "check"]),
            Step("hub-inventory", "inventory (no catalogue)", ".",
                 [sys.executable, "-I", "contracts/hub_inventory.py", "check", "--require-callers"]),
            Step("hub-inventory", "gate test names", ".", [sys.executable, "-I", "tools/ci-plan/gate_names.py", "check"]),
            Step("hub-inventory", "unit tests", ".", [sys.executable, "-m", "unittest", "contracts/test_hub_inventory.py",
                                                          "contracts/hub-inventory/test_callers.py",
                                                          "contracts/hub-inventory/test_production_hub.py"]),
        ]
    if sel.tooling:
        steps += [
            Step("tooling", "ci-plan unit tests", ".", ["python3", "-m", "unittest", "discover", "-s", "tools/ci-plan"]),
            Step("tooling", "check.py unit tests", ".", ["python3", "-m", "unittest", "monorepo/test_check.py", "monorepo/test_task_check.py"]),
            Step("tooling", "actionlint", ".", ["actionlint"], needs="" if shutil.which("actionlint") else "actionlint"),
        ]
    # What the Hub releases and what a deployment takes depend on what these files publish. Few and fast, so a task
    # check runs them too.
    if any(p.startswith((*RELEASE_SELECTION, *DEPLOYMENT_SELECTION)) for p in paths):
        steps.append(Step("release-selection", "main build admission and readiness tests", ".",
                          ["python3", "-m", "unittest", "discover", "-s", "tools", "-p", "test_main_deploy_ready.py", "-v"]))
    if any(p.startswith(DEPLOYMENT_SELECTION) for p in paths):
        steps.append(Step("release-selection", "deployment selection test", ".",
                          [*orbit_cargo(), "test", "--locked", "-p", "orbit-agent", "--bin", "orbit-agent",
                           DEPLOYMENT_SELECTION_TEST], {"CARGO_INCREMENTAL": "0"}))
    if any(p.startswith(RELEASE_SELECTION) for p in paths):
        steps += [
            Step("release-selection", "release selection tests", ".",
                 [*orbit_cargo(), "test", "--locked", "-p", "orbit-hub-projects", "--lib", "github::release::"],
                 {"CARGO_INCREMENTAL": "0"}),
        ]
    if prose_only(paths) and not steps:
        # Only exempt prose or AGENTS.md files changed (no CI job reads them): their links, offline.
        # Anything else that selected no step still fails strict runs.
        steps.append(Step("prose", "links in the changed prose", ".",
                          [sys.executable, "-I", str(ROOT / "monorepo/check.py"), "prose", *sorted(set(paths))]))
    info = {
        "paths": len(paths),
        "jobs": sorted(ci_plan.orbit_jobs(orbit) | sel.jobs()),
        "orbit_packages": orbit.packages,
        "orbit_releases": orbit.releases,
        "conn_core": sorted(n or "<workspace>" for n in sel.core),
        "panels": sorted(sel.panels),
        "full": sel.full,
        "conservative": sel.unknown,
    }
    return steps, info


# ---------------------------------------------------------------- running


def overlay_browser() -> str:
    """The browser for the required overlay run: CONN_OVERLAY_TEST_CHROME, else Chrome or Chromium on PATH,
    else "" (the runner then fails with no browser)."""
    if named := os.environ.get("CONN_OVERLAY_TEST_CHROME"):
        return named
    for name in ("google-chrome", "google-chrome-stable", "chromium", "chromium-browser"):
        if found := shutil.which(name):
            return found
    app = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
    return app if IS_MAC and os.access(app, os.X_OK) else ""


def missing_tool(s: Step, argv: list[str] | None = None) -> str:
    """The step's program when it cannot be found: on PATH, or relative to the step's folder."""
    program = (argv or s.argv)[0]
    if os.sep in program:
        path = Path(program) if os.path.isabs(program) else ROOT / s.cwd / program
        return "" if path.is_file() and os.access(path, os.X_OK) else program
    return "" if shutil.which(program, path={**os.environ, **s.env}.get("PATH")) else program


# The exit-code contract of `run` (and of monorepo/task-check.sh, which forwards it):
#   0  every check passed;
#   1  a check failed: a step ran and its program exited non-zero, other than with a setup exit;
#   2  setup, infrastructure or usage: a missing tool, a lockfile the run changed, no executed step, an
#      empty or unreadable range, a planning error, a step that could not start, or an unwritable report;
#      also a step whose exit says its environment failed, not its code (step_failure_class).
# When both classes occur, a check failure wins (exit 1): no setup fix makes a failed check pass, and the report
# still lists every setup failure.
EXIT_PASSED, EXIT_CHECK, EXIT_SETUP = 0, 1, 2
STATUS = {EXIT_PASSED: "passed", EXIT_CHECK: "check_failure", EXIT_SETUP: "setup_failure"}
# The agent keeps the first 64 summaries (crates/proto/src/instance_check.rs).
REPORT_STEPS = 64
REPORT_BYTES = 256 * 1024


# Signals something outside the step sends (a closed terminal, Ctrl-C, the OOM killer, a timeout or a stopped
# runner), as a negative status or as a shell's 128 + signal. A crash (SIGABRT, SIGSEGV, SIGBUS, SIGILL, SIGFPE)
# stays a check failure: the code under test raised it.
EXTERNAL_SIGNALS = frozenset({signal.SIGHUP, signal.SIGINT, signal.SIGKILL, signal.SIGTERM})
# 124: GNU timeout ended the program; 126: the program cannot execute; 127: the command was not found.
SETUP_EXITS = frozenset({124, 126, 127})
# Scripts with setup exits of their own, by their path in the repository:
#   dev/cargo.sh refuses before cargo starts: 11 when free disk stays below its floor, 2 when the target folder is on
#   a tmpfs /tmp (cargo itself exits 101, or 1, on a failed build or test);
#   contracts/hub-openapi/check-shape.sh stops with dev/cargo.sh's refusal instead of failing a proof;
#   conn/apps/server/tools/check.sh exits 2 when only setup failed (tools/check-lib.sh), or on a usage error.
SCRIPT_SETUP_EXITS = {
    "dev/cargo.sh": frozenset({2, 11}),
    "contracts/hub-openapi/check-shape.sh": frozenset({2, 11}),
    "conn/apps/server/tools/check.sh": frozenset({2}),
}


def step_failure_class(argv: list[str], rc: int, cwd: str = ".") -> str:
    """The class of a step that ran in `cwd` (relative to the repository) and exited `rc` != 0: "setup" when the
    environment failed, else "check"."""
    if rc < 0:
        return "setup" if -rc in EXTERNAL_SIGNALS else "check"
    if rc in SETUP_EXITS or rc - 128 in EXTERNAL_SIGNALS:
        return "setup"
    if argv and "/" in argv[0]:
        program = argv[0] if os.path.isabs(argv[0]) else os.path.normpath(os.path.join(cwd, argv[0]))
        for script, exits in SCRIPT_SETUP_EXITS.items():
            if (program == script or program.endswith("/" + script)) and rc in exits:
                return "setup"
    return "check"


def conn_timings(path: Path, rc: int) -> list[dict]:
    """Only use a complete check.sh run whose timings agree with its exit status."""
    steps = []
    try:
        if path.is_symlink() or not path.is_file():
            return []
        with path.open("rb") as stream:
            data = stream.read(64 * 1024 + 1)
        if len(data) > 64 * 1024:
            return []
        for line in data.splitlines():
            record = json.loads(line)
            label, result, seconds = record["label"], record["result"], record["seconds"]
            # check-lib.sh names a failure's class; a record without one (an older check-lib.sh) is a check failure.
            failure = record.get("failure", "check" if result == "failed" else None)
            if (not isinstance(label, str) or not label.strip() or len(label) > 96 or not label.isprintable()
                    or result not in ("passed", "failed", "skipped")
                    or (failure not in ("check", "setup") if result == "failed" else failure is not None)
                    or type(seconds) is not int or not 0 <= seconds <= 3600):
                return []
            steps.append({"group": "conn-server", "step": label, "result": result,
                          "failure": failure, "seconds": seconds})
    except (OSError, ValueError, TypeError, KeyError, RecursionError):
        return []
    # A killed check or a failed write can leave a valid JSONL prefix.
    if not steps or steps[-1]["step"] != "canary" or steps[-1]["result"] == "skipped" or outcome(steps) != rc:
        return []
    return steps


def run_swift_tests(s: Step, argv: list[str], replay: list[str]) -> int:
    """Stream XCTest and keep its final total and encoder measurements for Hub's log tail."""
    measurements = []
    summary = ""
    with subprocess.Popen(argv, cwd=ROOT / s.cwd, env={**os.environ, **s.env}, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, text=True, errors="replace") as process:
        for line in process.stdout:
            print(line, end="", flush=True)
            if "PSNR-Y=" in line or "stats:" in line:
                measurements.append(line.strip())
            elif re.match(r"\s*Executed \d+ tests?\b", line):
                summary = line.strip()
        rc = process.wait()
    replay.append(f"{s.label} (exit {rc})")
    for line in [*measurements, summary]:
        replay.extend(textwrap.wrap(line, width=159, break_on_hyphens=False))
    return rc


RUST_TEST_LINE = re.compile(r"test (\S+)(?: - should panic)? \.\.\. (ok|FAILED|ignored)\b")
RUST_RESULT_LINE = re.compile(r"test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;")


def suite_problem(suite: BusSuite, lines: list[str]) -> tuple[str, str]:
    """What libtest's output says of `suite`: its counts, and why it proves nothing ("" when it does). Cargo
    exits 0 when a filter matches no test, so the exit status alone is no proof."""
    results = [m.groups() for line in lines if (m := RUST_RESULT_LINE.match(line))]
    tests = [m.groups() for line in lines if (m := RUST_TEST_LINE.match(line))]
    passed = {name for name, result in tests if result == "ok"}
    if len(results) != 1:
        return "no result", f"{len(results)} test results instead of one"
    verdict, *numbers = results[0]
    ok, failed, ignored = map(int, numbers)
    counts = f"{ok} passed, {failed} failed, {ignored} ignored"
    if verdict != "ok" or failed:
        return counts, "a test failed"
    if not ok:
        return counts, "no test ran"
    if len(passed) != ok or any(not name.startswith(suite.modules) for name, _ in tests):
        return counts, "the tests that ran are not the suite's"
    if missing := [name for name in suite.required if name not in passed]:
        return counts, f"did not pass: {', '.join(missing)}"
    return counts, ""


def run_agent_bus_suite(s: Step, argv: list[str], replay: list[str]) -> tuple[int, list[dict]]:
    """Run one suite of the agent bus proof. Its report entry and its line in Hub's log tail name the commit and the
    counts, read from the run itself."""
    suite = AGENT_BUS_PROOF_SUITES[s.label.removeprefix(AGENT_BUS_PROOF_LABEL).strip()]
    head = (report_head() or "no commit")[:12]
    if git("status", "--porcelain").strip():
        head += "+changes"
    lines = []
    with subprocess.Popen(argv, cwd=ROOT / s.cwd, env={**os.environ, **s.env}, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, text=True, errors="replace") as process:
        for line in process.stdout:
            print(line, end="", flush=True)
            lines.append(line)
        rc = process.wait()
    counts, problem = suite_problem(suite, lines)
    if rc == 0 and problem:
        rc = EXIT_CHECK
    if rc:
        print(f"FAIL  {s.label}: {problem or 'the program failed'}", flush=True)
    label = f"{s.label} at {head}: {counts}"
    replay.append(f"{label} (exit {rc})")
    return rc, [{"group": s.group, "step": label, "result": "failed" if rc else "passed",
                 "failure": step_failure_class(argv, rc, s.cwd) if rc else None, "exit_code": rc}]


def run_program(s: Step, argv: list[str], timings: bool) -> tuple[int, list[dict]]:
    env = {**os.environ, **s.env}
    if timings and s.group == "conn-server" and argv in (
        ["tools/check.sh", "--group", "rust"],
        ["tools/check.sh", "--group", "fast-lint"],
    ):
        try:
            directory = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        except OSError:
            pass  # Timing collection is optional. Still run the check once.
        else:
            with directory as folder:
                path = Path(folder).absolute() / "timings.jsonl"
                env["CONN_CHECK_TIMINGS_FILE"] = str(path)
                rc = subprocess.run(argv, cwd=ROOT / s.cwd, env=env).returncode
                return rc, conn_timings(path, rc)
    return subprocess.run(argv, cwd=ROOT / s.cwd, env=env).returncode, []


def outcome(results: list[dict]) -> int:
    failures = {r.get("failure") for r in results if r["result"] == "failed"}
    if "check" in failures:
        return EXIT_CHECK
    return EXIT_SETUP if failures else EXIT_PASSED


def setup_failure(group: str, step: str, **extra) -> dict:
    return {"group": group, "step": step, "result": "failed", "failure": "setup", **extra}


def report_head() -> str | None:
    try:
        return git("rev-parse", "--verify", "--quiet", "HEAD").strip() or None
    except (OSError, subprocess.CalledProcessError):
        return None


def write_report(report: str | None, results: list[dict], task_check: bool = False) -> int:
    """The run's exit code; with `report`, also the JSON report: HEAD, the overall status and exit code, the
    failure counts by class and every step's result. An unwritable report is a setup failure."""
    code = outcome(results)
    if not report:
        return code
    # Count the original commands, even when several checks in one command failed or a failure
    # falls outside the receipt. Only the displayed steps expand.
    steps = [step for result in results for step in result.get("substeps", [result])]
    document = {
        "head": report_head(),
        "status": STATUS[code],
        "exit_code": code,
        "failures": {kind: sum(r["result"] == "failed" and r.get("failure") == kind for r in results)
                     for kind in ("check", "setup")},
        "steps": steps[:REPORT_STEPS] if task_check else steps,
    }
    try:
        payload = json.dumps(document, indent=2) + "\n"
        # json.dumps escapes non-ASCII, so the character count is also the byte count.
        while task_check and len(payload) > REPORT_BYTES and document["steps"]:
            document["steps"].pop()
            payload = json.dumps(document, indent=2) + "\n"
        Path(report).write_text(payload)
    except OSError as error:
        print(f"FAIL  cannot write the report {report}: {error.strerror or error}")
        return code if code == EXIT_CHECK else EXIT_SETUP
    return code


def static_step(s: Step) -> bool:
    if s.deferred:
        return False
    if s.argv[:2] == ["cargo", "fmt"]:
        return "--check" in s.argv
    return s.group == ALWAYS or (s.group, s.label) in {
        ("api-contract", "operations against docs/openapi.json"),
        ("orbit-docs", "flows check"),
        ("hub-inventory", "callers"), ("hub-inventory", "inventory (no catalogue)"),
        ("hub-inventory", "gate test names"), ("tooling", "actionlint"),
    }


def run_steps(steps: list[Step], report: str | None, strict: bool = False, task_check: bool = False,
              plan_seconds: float | None = None) -> int:
    """`strict` (task checks): a missing tool fails its step, a platform or live step is reported as
    inapplicable (never as passed), and a run with no step or no executed step fails. `task_check` (the
    --task-check profile) also fails a run with no executed step, strict or not, except on a Mac when every step that
    did not run was deferred to hosted Linux CI or is Linux-only (mac_all_deferred). The exit code follows
    the contract above; each result carries `failure` ("check", "setup" or None) and, when its program ran,
    `exit_code`, the program's own status (negative: the signal that ended it)."""
    results = []
    if strict and all(s.group == ALWAYS for s in steps):
        print("FAIL  the selection has no check step")
        results.append(setup_failure("task-check", "selection", message="the selection has no check step"))
        return write_report(report, results)
    lock_before = {p: digest(p) for p in LOCKFILES}
    replay = []

    def run_step(s: Step) -> dict:
        name = f"[{s.group}] {s.label}"
        base = {"group": s.group, "step": s.label}
        if s.deferred:
            print(f"SKIP  {name}: {s.deferred}", flush=True)
            return {**base, "result": "skipped", "failure": None, "reason": s.deferred}
        if s.needs:
            if not strict:
                print(f"SKIP  {name}: needs {s.needs}", flush=True)
                return {**base, "result": "skipped", "failure": None, "needs": s.needs}
            elif s.kind in ("platform", "live"):
                print(f"INAPPLICABLE ({s.kind})  {name}: needs {s.needs}", flush=True)
                return {**base, "result": "inapplicable", "failure": None, "kind": s.kind, "needs": s.needs}
            else:
                print(f"FAIL  {name}: missing {s.needs}", flush=True)
                return setup_failure(s.group, s.label, missing=s.needs)
        argv = s.strict_argv if strict and s.strict_argv else s.argv
        if strict and (program := missing_tool(s, argv)):
            print(f"FAIL  {name}: missing {program}", flush=True)
            return setup_failure(s.group, s.label, missing=program)
        print(f"RUN   {name}: (cd {s.cwd} && {' '.join(argv)})", flush=True)
        start = time.monotonic()
        try:
            if s.group == "remote-control" and argv[:3] == ["swift", "test", "--package-path"]:
                rc, substeps = run_swift_tests(s, argv, replay), []
            elif s.group == "orbit" and s.label.startswith(AGENT_BUS_PROOF_LABEL):
                rc, substeps = run_agent_bus_suite(s, argv, replay)
            else:
                rc, substeps = run_program(s, argv, bool(report))
        except OSError as error:
            # The program never started (not found, not executable, no such folder): nothing was checked.
            secs = round(time.monotonic() - start, 1)
            print(f"FAIL  {name}: cannot start {argv[0]}: {error.strerror or error}", flush=True)
            return setup_failure(s.group, s.label, seconds=secs, exit_code=None,
                                 message=f"cannot start {argv[0]}: {error.strerror or error}")
        secs = round(time.monotonic() - start, 1)
        if rc == 0:
            failure = None
        elif substeps:
            # conn_timings kept them only when their verdict is this exit status: a check failure wins.
            failure = "check" if any(r.get("failure") == "check" for r in substeps) else "setup"
        else:
            failure = step_failure_class(argv, rc, s.cwd)
        verdict = {None: "PASS", "check": "FAIL", "setup": "FAIL (setup)"}[failure]
        print(f"{verdict}  {name} in {secs}s (exit {rc})", flush=True)
        result = {**base, "result": "passed" if rc == 0 else "failed", "failure": failure,
                  "seconds": secs, "exit_code": rc}
        if substeps:
            if len(substeps) == 1:
                substeps[0].setdefault("seconds", secs)
            result["substeps"] = substeps
        return result

    if task_check and IS_LINUX:
        # Only static_step's quick, read-only checks overlap. Everything that builds or tests (Cargo, Swift, the Hub API
        # contract) runs after them, one step at a time. pool.map yields results in plan order.
        stop = Event()

        def validate(step):
            if stop.is_set():
                return None
            result = run_step(step)
            if result["result"] == "failed":
                stop.set()
            return result

        static = [s for s in steps if static_step(s)]
        with ThreadPoolExecutor(max_workers=4) as pool:
            results.extend(r for r in pool.map(validate, static) if r is not None)
        if not stop.is_set():
            for s in steps:
                if not static_step(s):
                    results.append(run_step(s))
                    if results[-1]["result"] == "failed":
                        break
    else:
        results.extend(run_step(s) for s in steps)
    changed = [p for p in LOCKFILES if digest(p) != lock_before[p]]
    if changed:
        print(f"FAIL  lockfiles changed during the run: {', '.join(changed)}")
        results.append(setup_failure("lockfiles", "unchanged", files=changed))
    failed = [r for r in results if r["result"] == "failed"]
    passed = sum(r["result"] == "passed" for r in results)
    selected_passed = sum(r["result"] == "passed" and r["group"] != ALWAYS for r in results)
    if task_check and IS_MAC and not selected_passed and not failed and mac_all_deferred(results):
        # Nothing here applies to macOS: hosted Linux CI runs every selected step. A pass that claims no step passed.
        deferred = sum("reason" in r for r in results)
        print(f"0 selected steps ran locally: no macOS-only check applies; {deferred} deferred to hosted Linux CI")
    elif (strict or task_check) and not selected_passed and not failed:
        print("FAIL  no check step ran: every selected step is inapplicable, skipped or deferred here")
        results.append(setup_failure("task-check", "executed", message="no check step ran"))
        failed = [results[-1]]
    if strict:
        inapplicable = sum(r["result"] == "inapplicable" for r in results)
        deferred = sum(r["result"] == "skipped" for r in results)
        checks = sum(r["failure"] == "check" for r in failed)
        print(f"\n{passed} passed, {inapplicable} inapplicable (platform or live), "
              f"{f'{deferred} deferred to hosted CI, ' if deferred else ''}{len(failed)} failed"
              f" ({checks} check, {len(failed) - checks} setup)")
        # Orbit hands back the tail of the log. Keep failed step names there without
        # repeating command arguments or subprocess output.
        for result in failed:
            rc = result.get("exit_code")
            suffix = f" (exit {rc})" if rc is not None else ""
            print(f"  [{result['group']}] {result['step']}{suffix}")
    else:
        print(f"\n{len(results) - len(failed)} of {len(results)} steps passed or skipped; {len(failed)} failed")
    for line in replay:
        print(line)
    # Planning is timing evidence only. It must never satisfy the executed-check guard.
    if plan_seconds is not None:
        results.insert(0, {"group": "task-check", "step": "plan", "result": "passed", "failure": None,
                           "seconds": plan_seconds})
    code = write_report(report, results, task_check)
    if code:
        print(f"exit {code}: {STATUS[code].replace('_', ' ')}")
    return code


def early_failure(report: str | None, stage: str, message: str) -> int:
    """A setup failure before any step: printed, and reported as the run's only result."""
    print(f"FAIL  {message}")
    return write_report(report, [setup_failure("task-check", stage, message=message)])


def digest(rel: str) -> str:
    p = ROOT / rel
    return hashlib.sha256(p.read_bytes()).hexdigest() if p.exists() else ""


# --task-check (monorepo/task-check.sh): fast local lint/compile/static checks on Linux, and the unit tests and changed
# integration tests of a few directly changed crates (add_direct_tests), and the Hub API contract when its inputs change.
# Heavy Rust test suites, multi-target/release builds, and negative proofs run on Hosted Draft PR CI's parallel runners
# (`rust` shards, `nats` shards, `conn-server-checks`, `conn-server-ci`, `conn-checks`, `remote-control`).
TASK_CHECK_DEFERRED = {
    ("conn-server", "tools/check.sh --group flows"),
    ("conn-server", "cargo build-musl-release"),
}
LINUX_CONTRACTS_SHAPE_STEPS = {
    ("contracts", "test"),
    ("contracts", "fetch (check-shape.sh is offline)"),
    ("contracts", "exporter shape proofs (hub-openapi/check-shape.sh)"),
}
LINUX_TASK_CHECK_DEFERRED_STEPS = {
    ("orbit", "test"),
    ("orbit", "doctests"),
    ("orbit", "live NATS tests"),
    ("orbit-core-yaml-nightly", "test"),
    ("remote-control", "test"),
    ("conn-core", "test"),
    *LINUX_CONTRACTS_SHAPE_STEPS,
}
DEFERRED_REASON = "deferred to hosted CI in --task-check mode"
# The workspaces whose directly changed crates run their unit tests on Linux, by step group.
DIRECT_TEST_WORKSPACES = {"orbit": ".", "conn-core": "conn", "contracts": "contracts"}
# Workspace manifests and lockfiles do not block direct crate tests; toolchain, lint and Cargo config files still do.
DIRECT_TEST_CROSS_CUTTING_FILES = surfaces.WORKSPACE_FILES - {"Cargo.toml", "Cargo.lock"}
DIRECT_TEST_LABEL = "unit tests of directly changed crates"
DIRECT_TEST_LIMIT = 12  # directly changed crates, over all three workspaces
# Too slow for a local check (over half of Orbit's test time), or outside CI's default test filter.
HOSTED_TEST_PACKAGES = {"orbit-hub", ci_plan.PROOF}
# orbit-hub runs only the tests of its changed modules.
HUB_FOLDER = "crates/hub"
HUB_ROOT = f"{HUB_FOLDER}/src/main.rs"
HUB_TARGETED_TEST_LABEL = "targeted unit tests of orbit-hub"
HUB_TARGETED_TEST_LIMIT = 120  # tests, over all changed modules
DIRECT_INTEGRATION_TEST_LABEL = "changed integration tests"
DIRECT_INTEGRATION_TEST_LIMIT = 8  # test targets, over all three workspaces

# Fast cross-crate contract invariants run in Linux --task-check whenever their inputs change, even in wide changes.
# Matches CRATES in crates/agent/tests/action_codes.rs (verified by monorepo/test_check.py).
ACTION_CODES_CRATES = (
    "agent", "agent-database", "agent-tools", "agent-vpn", "ai-forwarder", "atomic-file",
    "broker-handoff", "broker-inspect", "bulk", "caddy", "command", "core-yaml", "dns", "docker",
    "firewall", "git", "host", "http", "http1-server", "incus", "power", "proto", "proxy",
    "redact", "vpn-zone",
)
ACTION_CODES_ROOTS = (*(f"crates/{name}/src/" for name in ACTION_CODES_CRATES), "contracts/bus-proto/src/")
ACTION_CODES_FILES = {
    "crates/proto/src/action_codes.txt",
    "crates/proto/src/action_codes.rs",
    "crates/agent/tests/action_codes.rs",
}
ACTION_CODES_LABEL = "agent action codes"

GITHUB_APP_EVENTS_INPUTS = {"crates/hub-core/src/db/github.rs"}
GITHUB_APP_EVENTS_FILTERS = ("api::github::tests::", "github::actions::observe::tests::")
GITHUB_APP_EVENTS_LABEL = "GitHub App event invariants"

HUB_ROUTE_INVENTORY_FILTER = "api::tests::route_inventory_tests::registered_routes_export_with_admission_and_idempotency"
HUB_ROUTE_INVENTORY_LABEL = "Hub route inventory"


def exporter_shape_input(path: str) -> bool:
    """Whether `path` affects docs/openapi.json's derived slots or contracts/hub-openapi's shape proofs."""
    if any(surfaces.match(path, pattern) for pattern in surfaces.CONTRACTS_INERT):
        return False
    return (path in {"docs/openapi.json", "contracts/Cargo.toml", "contracts/Cargo.lock"}
            or path.startswith(surfaces.DOCUMENT_SOURCES))


def action_codes_input(path: str) -> bool:
    """Whether `path` is scanned by crates/agent/tests/action_codes.rs."""
    if path in ACTION_CODES_FILES:
        return True
    if not path.endswith(".rs"):
        return False
    for root in ACTION_CODES_ROOTS:
        if path.startswith(root):
            return all("test" not in part for part in path.removeprefix(root).split("/"))
    return False


def hub_route_inventory_input(path: str) -> bool:
    """Whether a changed non-test Hub API source can add, change or drop a registered HTTP route."""
    prefix = f"{HUB_FOLDER}/src/api/"
    if not path.startswith(prefix) or not path.endswith(".rs"):
        return False
    return not any(part in ("tests", "tests.rs") or part.endswith(("_tests", "_tests.rs"))
                   for part in path.removeprefix(prefix).split("/"))

# --task-check on a Mac: a macOS task VM (two slots per host) runs macOS checks, Remote Control and the prose check
# that a prose-only change selects. Every other step Linux can run is deferred to hosted Linux CI, which runs it for
# every pull request; compiling Orbit's Linux crates, Conn's core and server or the contracts on a Mac checks nothing
# CI does not. Whole groups by name, single steps by (group, label).
MAC_TASK_CHECK_GROUPS = {"orbit-macos", "remote-control", "prose"}
MAC_TASK_CHECK_STEPS = {
    ("conn-desktop", "fmt"),
    ("conn-desktop", "clippy"),
    ("orbit", "macOS agent tests"),
    ("conn-ios", "ConnCore.xcframework"),
}
MAC_DEFERRED_REASON = "deferred to hosted Linux CI in macOS --task-check mode"


def mac_task_check_step(s: Step) -> bool:
    return s.group in MAC_TASK_CHECK_GROUPS or (s.group, s.label) in MAC_TASK_CHECK_STEPS


def full_trusted(path: str) -> bool:
    # Match surfaces.select, including its test-only and prose exceptions.
    return (path not in surfaces.TRUSTED_PROSE
            and not (path.startswith(surfaces.TRUSTED_TEST_PREFIXES) and path.endswith(".py"))
            and any(path == p or (p.endswith("/") and path.startswith(p)) for p in surfaces.FULL_TRUSTED_PREFIXES))


def direct_orbit_packages(workspace: ci_plan.Workspace, paths: set[str], packages: list[str]) -> list[str]:
    """Mirror ci_plan.plan's test inputs before normal and dev reverse dependencies are added.

    Root manifest/lockfile (`Cargo.toml`, `Cargo.lock`) and `tools/ci-plan/` edits do not force
    workspace-wide local clippy in --task-check; Hosted CI's rust-clippy covers every crate."""
    if paths & (ci_plan.CONFIG | ci_plan.TEST_CONFIG):
        return packages

    sources, _, _ = workspace.includes(paths)
    changed = {p for p in paths if not p.startswith(ci_plan.CORE_YAML_BINS)
               and not any(surfaces.match(p, pattern) for pattern in surfaces.CONTRACTS_INERT)}
    for name, folder in workspace.paths.items():
        if any(p.startswith(folder + "/") for p in changed):
            sources.add(name)
    if "docs/openapi.json" in changed:
        sources.add(ci_plan.RELEASE_PACKAGES["orbit-hub"])
    if any(p.startswith(ci_plan.NODE_FILES) and not p.endswith(".md") for p in changed):
        sources.add(ci_plan.RELEASE_PACKAGES["orbit-agent"])
    if any(p.startswith("dev/fanout/") for p in changed):
        sources.add(ci_plan.PROOF)
    else:
        sources.discard(ci_plan.PROOF)
    return sorted(sources.intersection(packages))


def narrow_orbit(paths: set[str], steps: list[Step], info: dict, workspace: ci_plan.Workspace) -> None:
    """Narrow local Orbit clippy to directly changed crates; reverse dependents run in Hosted CI."""
    packages = info["orbit_packages"]
    direct = direct_orbit_packages(workspace, paths, packages)
    if not direct:
        info["orbit_clippy_packages"] = []
        for step in steps:
            if step.group == "orbit" and not step.deferred and step.label == "clippy":
                step.deferred = DEFERRED_REASON
        return
    omitted = sorted(set(packages) - set(direct))
    if not omitted:
        return

    def command(tool, crates):
        return [*orbit_cargo(), tool, "--locked", *(a for n in crates for a in ("-p", n))]

    info["orbit_clippy_packages"] = direct
    for step in steps:
        if step.group == "orbit" and not step.deferred and step.label == "clippy":
            step.argv = [*command("clippy", direct), "--tests", "--", "-D", "warnings"]
    steps.append(Step(
        "orbit", "reverse-dependent clippy", ".",
        [*command("clippy", omitted), "--tests", "--", "-D", "warnings"],
        {"CARGO_INCREMENTAL": "0"}, deferred=DEFERRED_REASON,
    ))


def contracts_members() -> dict[str, str]:
    """The packages of the contracts workspace, as {name: folder}."""
    folders = (f"contracts/{member}" for member in
               ci_plan.read_toml(ROOT / "contracts/Cargo.toml")["workspace"]["members"])
    return {ci_plan.read_toml(ROOT / folder / "Cargo.toml")["package"]["name"]: folder for folder in folders}


def workspace_wide(path: str) -> bool:
    """Whether a path changes toolchain, lint or Cargo config across a workspace in DIRECT_TEST_WORKSPACES,
    a scoped workflow, or the selector itself. Manifests and lockfiles (Cargo.toml, Cargo.lock) are excluded
    so dependency bumps still run direct crate tests."""
    folder, _, name = path.rpartition("/")
    cargo_config = any(path.startswith(".cargo/" if ws == "." else f"{ws}/.cargo/")
                       for ws in DIRECT_TEST_WORKSPACES.values())
    return (path.startswith("tools/ci-plan/") or path in ci_plan.CONFIG | ci_plan.TEST_CONFIG
            or path in surfaces.SCOPED_WORKFLOWS or path in surfaces.CONN_ALL or path in surfaces.CONN_WIDE
            or cargo_config
            or (folder or ".") in DIRECT_TEST_WORKSPACES.values() and name in DIRECT_TEST_CROSS_CUTTING_FILES)


def direct_test_crates(paths: list[str], info: dict, groups, *, graphs, workspace) -> dict[str, dict[str, str]]:
    """The directly changed crates of each step group, as {name: folder}; never their reverse dependents."""
    crates = {}
    if "orbit" in groups:
        workspace = workspace if workspace is not None else _root_workspace()
        orbit_paths = surfaces.select(set(paths), ROOT, graphs).orbit_paths
        crates["orbit"] = {name: workspace.paths[name]
                           for name in direct_orbit_packages(workspace, orbit_paths, info.get("orbit_packages", []))}
    changed = [p for p in paths if not any(surfaces.match(p, pattern) for pattern in surfaces.CONTRACTS_INERT)]
    if "conn-core" in groups:
        graph = graphs() if callable(graphs) else graphs
        core_selected = info.get("conn_core", ())
        crates["conn-core"] = {name: folder for folder, name in graph.members["conn-core"].items()
                               if ("<workspace>" in core_selected or name in core_selected)
                               and any(p.startswith(folder + "/") for p in changed)}
    if "contracts" in groups:
        # The planner reads no graph of this workspace.
        crates["contracts"] = {name: folder for name, folder in contracts_members().items()
                               if any(p.startswith(folder + "/") for p in changed)}
    return crates


RUST_NOISE = re.compile(r"""//[^\n]*|/\*|(?<!\w)[bc]?r(?P<hashes>\#*)".*?"(?P=hashes)|"(?:\\.|[^"\\])*"
                            |'(?:\\(?:x..|u\{[^}]*\}|.)|[^\\'])'""", re.S | re.X)
RUST_COMMENT_EDGE = re.compile(r"/\*|\*/")
RUST_PLAIN_STRING = re.compile(r'"[\w./-]+"')
RUST_ATTRIBUTE = r"\[(?:[^\[\]]|\[[^\[\]]*\])*\]\s*"
RUST_INNER_ATTRIBUTES = re.compile(rf"\s*(?:#!{RUST_ATTRIBUTE})*")
RUST_ITEM = re.compile(rf"(?P<attributes>(?:#{RUST_ATTRIBUTE})+)"
                       r"|\b(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+(?:r#)?(?P<module>\w+)\s*(?P<end>[;{])"
                       r"|\bmacro_rules\s*!\s*(?:r#)?(?P<macro>\w+)\s*(?=[({\[])"
                       r"|\bpub\b\s*(?:\([^)]*\)\s*)?\buse\b(?P<reexport>[^;]*);|[{}]")
RUST_BRACKET = re.compile(r"[(\[{]|[)\]}]")
RUST_TEST = re.compile(r"#\[(?:[\w:]+::)?test(?:\b|\s*\()")
RUST_CFG = re.compile(r"\[\s*cfg\s*\(([^\]]*)\)\s*\]")
RUST_PATH = re.compile(r'#\[\s*path\s*=\s*"([^"]+)"\s*\]')
# What holds in a local Linux test build, beside the crate's default features (default_features).
RUST_LINUX_TEST_CFG = {("test", ""), ("unix", ""), ("debug_assertions", ""), ("target_os", "linux"),
                       ("target_family", "unix")}


def rust_code(text: str) -> str:
    """Rust source without comments, and with only plain strings kept, so quoted code never counts as code."""
    out, at = [], 0
    while found := RUST_NOISE.search(text, at):
        out.append(text[at:found.start()])
        token, at = found.group(), found.end()
        if token == "/*":  # Block comments nest.
            depth = 1
            while depth:
                edge = RUST_COMMENT_EDGE.search(text, at)
                if not edge:
                    at = len(text)
                    break
                depth += 1 if edge.group() == "/*" else -1
                at = edge.end()
        out.append(" " if token.startswith("/") else token if RUST_PLAIN_STRING.fullmatch(token) else '""')
    return "".join(out) + text[at:]


def default_features(manifest: dict) -> set[str]:
    """The features of the package itself that a plain `cargo test -p <package>` turns on."""
    features, enabled = manifest.get("features", {}), set()
    pending = ["default"] if "default" in features else []
    while pending:
        name = pending.pop()
        # `dep:<crate>` and `<crate>/<feature>` turn on nothing a `cfg` of this package sees.
        if name not in enabled and not re.search("[:/]", name):
            enabled.add(name)
            pending += features.get(name, ())
    return enabled


def rust_built(attributes: str, features: set[str]) -> bool:
    """Whether every `cfg` in `attributes` holds in a local Linux test build with these Cargo features."""
    def holds(tokens: list[str]) -> bool:
        name = tokens.pop(0)
        if tokens[:1] == ["("]:
            tokens.pop(0)
            values = []
            while tokens[0] != ")":
                values.append(holds(tokens))
                if tokens[0] == ",":
                    tokens.pop(0)
            tokens.pop(0)
            return not values[0] if name == "not" else any(values) if name == "any" else all(values)
        value = ""
        if tokens[:1] == ["="]:
            value = tokens[1].strip('"')
            del tokens[:2]
        return value in features if name == "feature" else (name, value) in RUST_LINUX_TEST_CFG
    return all(holds(re.findall(r'\w+|"[^"]*"|[(),=]', cfg)) for cfg in RUST_CFG.findall(attributes))


def rust_group_end(code: str, at: int) -> int:
    """The end of the bracketed group that opens at `at`. Rust source always balances its brackets."""
    depth = 0
    for bracket in RUST_BRACKET.finditer(code, at):
        depth += 1 if bracket.group() in "([{" else -1
        if not depth:
            return bracket.end()
    return len(code)


def rust_inside(module: str, parent: str) -> bool:
    """Whether `module` is `parent` or one of its descendants. The crate root is ""."""
    return not parent or f"{module}::".startswith(f"{parent}::")


def rust_tests(root: str, features: set[str]) -> tuple[dict[str, list[str]], Counter]:
    """The module tree of the crate root `root`, read without a build: each file's module paths, and how many tests
    each module (inline ones included) runs itself on Linux with `features` and without `--ignored`. A macro
    that writes tests leaves every module that can see it without a known count: math.inf. Those are its own module
    and the descendants, or the whole crate once it is exported, re-exported or under #[macro_use]."""
    files: dict[str, list[str]] = {}
    tests: Counter = Counter()
    macros: list[tuple[str, str, bool]] = []  # (module, name, exported) of those that write tests
    reexports: list[tuple[str, str]] = []  # (module, what its `pub use` names)

    def runs(attributes: str) -> bool:
        return bool(RUST_TEST.search(attributes)) and "#[ignore" not in attributes and rust_built(attributes, features)

    def scope_built(code: str, at: int) -> bool:
        """Whether the inner attributes of the file or inline module that starts at `at` keep it in the build."""
        return rust_built(RUST_INNER_ATTRIBUTES.match(code, at).group(), features)

    def walk(file: str, module: tuple[str, ...], owns_folder: bool, parents: tuple[str, ...]) -> None:
        if file in parents or not (ROOT / file).is_file():
            return
        code = rust_code((ROOT / file).read_text(encoding="utf-8", errors="replace"))
        if not scope_built(code, 0):
            return
        files.setdefault(file, []).append("::".join(module))
        folder = posixpath.dirname(file)
        # The crate root, a mod.rs and a #[path] file look for their modules beside them, any other file in its folder.
        children = folder if owns_folder else file.removesuffix(".rs")
        scopes: list[tuple[str, bool]] = []  # (inline module or "", built) of each open brace
        attributes, attributes_end, at = "", -1, 0
        while item := RUST_ITEM.search(code, at):
            at = item.end()
            built = all(live for _, live in scopes)
            inline = [name for name, _ in scopes if name]
            if item["attributes"]:
                attributes, attributes_end = item["attributes"], at
                if built and runs(attributes):
                    tests["::".join((*module, *inline))] += 1
                continue
            if item.group() == "}":
                if scopes:
                    scopes.pop()
                continue
            if item.group() == "{":
                scopes.append(("", True))
                continue
            own = attributes if attributes_end == item.start() else ""
            built = built and rust_built(own, features)
            if item["macro"]:
                body, at = at, rust_group_end(code, at)
                if built and any(runs(found["attributes"] or "") for found in RUST_ITEM.finditer(code, body, at)):
                    macros.append(("::".join((*module, *inline)), item["macro"], "macro_export" in own))
                continue
            if item["reexport"]:
                if built:
                    reexports.append(("::".join((*module, *inline)), item["reexport"]))
                continue
            name = item["module"]
            child = (*module, *inline, name)
            if built and "macro_use" in own:  # Its macros reach the parent module.
                reexports.append(("::".join(child), "*"))
            if item["end"] == "{":
                scopes.append((name, built and scope_built(code, at)))
            elif built:
                base = "/".join((children, *inline))
                if path := RUST_PATH.search(own):
                    target = posixpath.normpath(posixpath.join(base if inline else folder, path[1]))
                    walk(target, child, True, (*parents, file))
                elif (ROOT / f"{base}/{name}.rs").is_file():
                    walk(f"{base}/{name}.rs", child, False, (*parents, file))
                else:
                    walk(f"{base}/{name}/mod.rs", child, True, (*parents, file))

    walk(root, (), True, ())
    for module, name, exported in macros:
        # An importer can rename an escaped macro, so its calls cannot be found by name.
        escaped = exported or any(rust_inside(user, module) and re.search(rf"\*|\b{name}\b", names)
                                  for user, names in reexports)
        seen = {module, *tests, *(m for modules in files.values() for m in modules)}
        tests.update({m: math.inf for m in seen if escaped or rust_inside(m, module)})
    return files, tests


def hub_test_filters(paths: list[str]) -> list[str]:
    """The changed orbit-hub modules whose tests fit within HUB_TARGETED_TEST_LIMIT, without those inside another one.
    When the union exceeds the budget, greedily retain the smallest fitting modules instead of dropping all of them."""
    files, tests = rust_tests(HUB_ROOT, default_features(ci_plan.read_toml(ROOT / HUB_FOLDER / "Cargo.toml")))
    selected = set()
    for module in {m for path in paths for m in files.get(path, ()) if m}:
        if 0 < sum(n for name, n in tests.items() if rust_inside(name, module)) <= HUB_TARGETED_TEST_LIMIT:
            selected.add(module)
    filters = sorted(m for m in selected if not any(m != other and rust_inside(m, other) for other in selected))

    # libtest matches a filter anywhere in a test's name, so count what these filters really run.
    def matched_count(mods: list[str]) -> float:
        return sum(n for name, n in tests.items() if any(f"{m}::" in f"{name}::" for m in mods))

    if matched_count(filters) <= HUB_TARGETED_TEST_LIMIT:
        return filters
    kept: list[str] = []
    for module in sorted(filters, key=lambda m: (matched_count([m]), m)):
        if matched_count([*kept, module]) <= HUB_TARGETED_TEST_LIMIT:
            kept.append(module)
    return sorted(kept)


def integration_roots(folder: str, manifest: dict) -> dict[str, str]:
    """The root file of each integration test target that `cargo test --test <name>` can run for the crate at `folder`:
    its [[test]] entries, and those Cargo discovers in `tests/`."""
    found = {}
    for path in (ROOT / folder / "tests").glob("[!.]*"):
        root = path if path.suffix == ".rs" else path / "main.rs"
        if root.is_file():
            found[path.stem if root == path else path.name] = root.relative_to(ROOT).as_posix()
    declared = {test["name"]: posixpath.normpath(posixpath.join(folder, test["path"])) if "path" in test
                else found.get(test["name"], f"{folder}/tests/{test['name']}.rs") for test in manifest.get("test", ())}
    # Cargo skips a target without its features, and one without the harness runs no #[test].
    features = default_features(manifest)
    roots = {test["name"]: declared[test["name"]] for test in manifest.get("test", ())
             if test.get("harness", True) and features.issuperset(test.get("required-features", ()))}
    if manifest["package"].get("autotests", True):
        roots |= {name: root for name, root in found.items()
                  if name not in declared and root not in declared.values()}
    return roots


def integration_targets(paths: list[str], folder: str) -> list[str]:
    """The integration test targets of the crate at `folder` whose module tree holds a changed file and at least one
    runnable test."""
    manifest = ci_plan.read_toml(ROOT / folder / "Cargo.toml")
    features = default_features(manifest)
    selected = []
    for name, root in integration_roots(folder, manifest).items():
        files, tests = rust_tests(root, features)
        if tests.total() and not files.keys().isdisjoint(paths):
            selected.append(name)
    return sorted(selected)


def add_direct_tests(paths: list[str], steps: list[Step], info: dict, *, graphs=None, workspace=None) -> None:
    """Run the unit tests and the changed integration tests of a few directly changed crates beside each workspace's
    `test` step, which stays deferred: hosted CI runs the rest and every reverse dependent. orbit-hub runs only the unit
    tests of its changed modules. A wide change gets no local test step."""
    keep_contracts = any(exporter_shape_input(p) for p in paths)
    tests = {s.group: s for s in steps
             if s.group in DIRECT_TEST_WORKSPACES and s.label == "test" and not s.deferred and not s.needs
             and not (keep_contracts and s.group == "contracts")}
    if not tests:
        return
    crates, reason = {}, ""
    if info.get("full") or info.get("conservative") or any(map(workspace_wide, paths)):
        reason = "the change is cross-cutting"
    else:
        crates = direct_test_crates(paths, info, tests, graphs=graphs if graphs is not None else _root_graphs,
                                    workspace=workspace)
        if keep_contracts and "orbit" in crates:
            # The active `contracts` workspace `test` step already tests every contract package.
            for name in contracts_members():
                crates["orbit"].pop(name, None)
        count = len({name for group in crates.values() for name in group})
        if count > DIRECT_TEST_LIMIT:
            reason = f"{count} directly changed crates, over the limit of {DIRECT_TEST_LIMIT}"
    if reason:
        for step in tests.values():
            step.deferred = f"{DEFERRED_REASON}: {reason}"
        return
    # Some contracts crates are Orbit members too: their own workspace tests them once.
    own = {group: {name: folder for name, folder in crates[group].items()
                   if name != ci_plan.PROOF and (group != "orbit" or name not in crates.get("contracts", ()))}
           for group in tests}
    targets = {(group, name): found for group in own for name, folder in own[group].items()
               if (found := integration_targets(paths, folder))}
    if sum(map(len, targets.values())) > DIRECT_INTEGRATION_TEST_LIMIT:
        targets = {}
    for group, step in tests.items():
        cargo = orbit_cargo() if group == "orbit" else ("cargo",)
        local = {name: folder for name, folder in own[group].items() if name not in HOSTED_TEST_PACKAGES}
        added = []
        if local:
            # --lib errors on a selection of binary-only crates such as orbit-dns.
            lib = ["--lib"] if any((ROOT / folder / "src/lib.rs").is_file() for folder in local.values()) else []
            added.append(Step(group, DIRECT_TEST_LABEL, step.cwd,
                              [*cargo, "test", "--locked", *package_args(sorted(local)), *lib, "--bins"], step.env))
        if "orbit-hub" in own[group] and (filters := hub_test_filters(paths)):
            added.append(Step(group, HUB_TARGETED_TEST_LABEL, step.cwd,
                              [*cargo, "test", "--locked", "-p", "orbit-hub", "--bin", "orbit-hub", "--",
                               "--test-threads=4", *(f"{m}::" for m in filters)], step.env))
        for name in sorted(own[group]):
            if found := targets.get((group, name)):
                added.append(Step(group, f"{DIRECT_INTEGRATION_TEST_LABEL} ({name})", step.cwd,
                                  [*cargo, "test", "--locked", "-p", name, *(a for t in found for a in ("--test", t)),
                                   "--", "--test-threads=4"], step.env))
        at = steps.index(step)
        steps[at:at] = added


def add_fast_contract_checks(paths: list[str], steps: list[Step]) -> None:
    """Run fast cross-crate contract invariants on Linux --task-check before the deferred Orbit `test` step."""
    added: list[Step] = []
    if any(action_codes_input(p) for p in paths):
        already = any(
            not s.deferred and not s.needs and s.group == "orbit"
            and s.label == f"{DIRECT_INTEGRATION_TEST_LABEL} (orbit-agent)"
            and "action_codes" in s.argv
            for s in steps
        )
        if not already:
            added.append(Step(
                "orbit", ACTION_CODES_LABEL, ".",
                [*orbit_cargo(), "test", "--locked", "-p", "orbit-agent", "--test", "action_codes"],
                {"CARGO_INCREMENTAL": "0"},
            ))
    if not GITHUB_APP_EVENTS_INPUTS.isdisjoint(paths):
        already = any(
            not s.deferred and not s.needs and s.group == "orbit" and s.label == DIRECT_TEST_LABEL
            and "--lib" in s.argv
            and any(s.argv[i:i + 2] == ["-p", "orbit-hub-projects"] for i in range(len(s.argv) - 1))
            for s in steps
        )
        if not already:
            added.append(Step(
                "orbit", GITHUB_APP_EVENTS_LABEL, ".",
                [*orbit_cargo(), "test", "--locked", "-p", "orbit-hub-projects", "--lib", "--",
                 "--test-threads=4", *GITHUB_APP_EVENTS_FILTERS],
                {"CARGO_INCREMENTAL": "0"},
            ))
    if any(hub_route_inventory_input(p) for p in paths):
        has_api_contract = any(
            not s.deferred and not s.needs and s.argv == ["contracts/check-hub-api.sh"]
            for s in steps
        )
        has_targeted = any(
            not s.deferred and not s.needs and s.group == "orbit" and s.label == HUB_TARGETED_TEST_LABEL
            and "--test-threads=4" in s.argv
            and any(f in HUB_ROUTE_INVENTORY_FILTER
                    for f in s.argv[s.argv.index("--test-threads=4") + 1:])
            for s in steps
        )
        if not has_api_contract and not has_targeted:
            added.append(Step(
                "orbit", HUB_ROUTE_INVENTORY_LABEL, ".",
                [*orbit_cargo(), "test", "--locked", "-p", "orbit-hub", "--bin", "orbit-hub", "--",
                 "--test-threads=4", HUB_ROUTE_INVENTORY_FILTER],
                {"CARGO_INCREMENTAL": "0"},
            ))
    if not added:
        return
    at = next((i for i, s in enumerate(steps) if (s.group, s.label) == ("orbit", "test")), len(steps))
    steps[at:at] = added


# The proof of the agent's message bus. A change of the bus modules runs it whatever else it touches, since the modules' own
# dependencies reach the root lockfile, and then add_direct_tests leaves every Rust test to hosted CI. It adds to that rule
# and changes nothing of it.
AGENT_BUS_PROOF_LABEL = "agent bus proof"
AGENT_BUS_PROOF_INPUTS = {f"crates/agent/src/{name}.rs" for name in
                          ("bus", "bus_tests", "bus_orders", "bus_orders_tests", "hub_calls", "hub_calls_tests",
                           "test_bus", "transport", "transport_tests", "ways", "ways_tests")} | {
                              "crates/hub/src/core_tests/core_agent_transport.rs"} | {f"crates/ai-forwarder/src/{name}.rs" for name in ("uplink", "uplink_tests")}


@dataclass(frozen=True)
class BusSuite:
    """One step of the agent bus proof: the tests of one test program whose names begin with one of `modules`."""
    modules: tuple[str, ...]
    # The tests it must hold, each with its module: those that need a real orbit_bus::Bus and prove what no other one does.
    required: tuple[str, ...] = ()
    package: str = "orbit-agent"
    target: tuple[str, ...] = ("--lib",)
    # libtest matches parts of names, so a filter can match another suite's tests too.
    skip: tuple[str, ...] = ()
    # Runs the tests that compare the bus with a real nats-server, which are ignored elsewhere.
    nats: bool = False


def bus_suite(module: str, *required: str, **more) -> BusSuite:
    """The suite of the library module `module`."""
    return BusSuite((f"{module}::tests::",), tuple(f"{module}::tests::{name}" for name in required), **more)


AGENT_BINARY = ("--bin", "orbit-agent")
AGENT_BUS_PROOF_SUITES = {
    "bus": bus_suite(
        "bus", "the_connection_follows_the_bus_without_a_restart",
        "the_certificate_is_renewed_before_it_ends_and_the_connection_stays",
        "a_missing_malformed_or_changed_pin_connects_to_nothing",
        "no_secret_of_the_node_reaches_a_log_an_error_or_the_hub",
        "a_dialed_connection_is_a_new_one_beside_the_agents_own",
        "a_kept_certificate_opens_a_connection_for_a_question_alone",
        "the_mac_agent_opens_no_bus_connection"),
    "bus_orders": bus_suite(
        "bus_orders", "a_running_order_is_joined_on_the_bus_that_the_connection_moved_to",
        "a_running_order_is_joined_and_outlives_its_call_and_its_connection",
        "an_order_first_seen_over_nats_does_not_run_again_over_the_bus",
        "a_lost_reply_to_node_remove_tears_nothing_down",
        "node_remove_ends_the_agent_only_after_its_receipt_is_stored",
        "a_receipt_whose_confirmation_was_lost_is_offered_again_without_its_order",
        "only_the_hubs_confirmation_of_a_receipt_ends_the_agent",
        "no_receipt_is_offered_once_nobody_serves_the_orders",
        "an_open_call_keeps_no_offer_alive_once_nobody_serves_the_orders",
        "no_parameter_reaches_a_log_an_error_or_the_journal"),
    "hub_calls": bus_suite(
        "hub_calls", "every_valid_call_reaches_its_handler_over_the_bus",
        "an_unknown_unreadable_or_panicking_call_fails_with_its_reason_alone",
        "a_stalled_log_reader_delays_neither_another_reader_nor_a_call",
        "a_closed_log_and_a_lost_connection_end_the_source",
        "no_log_shows_what_a_call_or_a_live_log_holds"),
    "journal": bus_suite("journal"),
    "orders": bus_suite("orders", skip=("bus_orders::tests::",)),
    "lane": bus_suite("lane", "bulk_requests_go_over_the_bus_and_wait_for_the_hub"),
    "calls beside NATS": BusSuite(
        ("hub_calls::tests::live_nats_",), ("hub_calls::tests::live_nats_every_call_gets_the_same_answer_over_both",),
        nats=True),
    "transport": bus_suite(
        "transport", "the_bus_comes_first_and_without_it_the_agent_works_over_nats_and_moves_later",
        "neither_way_is_an_error_and_a_node_that_may_not_ask_loses_no_time",
        "an_origin_that_an_order_brings_takes_the_running_agent_to_the_bus",
        "everything_on_the_line_goes_along_when_the_way_changes"),
    "leaving NATS": BusSuite(
        ("transport::tests::live_nats_",),
        ("transport::tests::live_nats_each_queued_order_runs_once_and_then_the_connection_closes",
         "transport::tests::live_nats_an_order_a_former_process_left_unacknowledged_is_finished_first",
         "transport::tests::live_nats_a_restart_at_any_step_loses_and_repeats_nothing",
         "transport::tests::live_nats_the_agent_stays_for_a_running_order_and_a_receipt_that_jetstream_forgot",
         "transport::tests::live_nats_a_drain_waits_for_an_unreachable_server_and_goes_on_after_a_lost_session",
         "transport::tests::live_nats_an_agent_on_nats_keeps_its_connection_until_it_leaves",
         "transport::tests::live_nats_a_missing_consumer_keeps_nats_until_there_is_one_that_has_nothing_left",
         "transport::tests::live_nats_only_a_consumer_that_reports_its_zeros_has_nothing_left",
         "transport::tests::live_nats_no_parameter_reaches_the_log"),
        nats=True),
    "agent ways": BusSuite(
        ("ways::tests::live_nats_", "process_states::tests::live_nats_"),
        ("ways::tests::live_nats_an_installed_agent_learns_the_origin_and_moves_to_the_bus_while_it_runs",
         "ways::tests::live_nats_an_agent_that_starts_on_the_bus_needs_no_nats_and_drains_it_later",
         "ways::tests::live_nats_a_rolled_back_broker_takes_a_draining_agent_back_without_a_restart",
         "ways::tests::live_nats_the_settings_an_agent_follows_come_over_the_bus_once_it_is_there",
         "ways::tests::live_nats_a_report_that_nats_did_not_store_proves_no_health_whoever_sent_it",
         "ways::tests::live_nats_an_update_is_confirmed_after_a_failed_bus_attempt_or_rolled_back",
         "process_states::tests::live_nats_the_hub_gets_everything_over_the_bus_once_the_agent_is_there"),
        target=AGENT_BINARY, nats=True),
    "agent start": BusSuite(
        ("ways::tests::the_bus_hears_", "ways::tests::an_agent_under_"),
        ("ways::tests::the_bus_hears_nothing_of_a_node_before_its_firewall_is_restored",
         "ways::tests::an_agent_under_its_legacy_name_stays_off_the_bus"),
        target=AGENT_BINARY),
    # The agent's library against the Hub's own records, callout and receipts.
    "agent and Hub": BusSuite(
        ("core_tests::core_agent_transport::live_nats_",),
        ("core_tests::core_agent_transport::"
         "live_nats_an_agent_finishes_its_move_to_the_identity_before_it_gets_on_the_bus",
         "core_tests::core_agent_transport::live_nats_a_fresh_node_leaves_nats_on_its_consumers_own_word",
         "core_tests::core_agent_transport::live_nats_an_admission_does_not_wait_for_the_consumer_that_it_asks_for",
         "core_tests::core_agent_transport::"
         "live_nats_a_restarted_hub_gets_the_result_of_an_order_that_an_agent_finishes_as_it_leaves"),
        package="orbit-hub", target=("--bin", "orbit-hub"), nats=True),
    "uplink": bus_suite(
        "uplink", "model_access_over_the_bus_follows_notices_reconnects_and_another_hub",
        "a_credential_request_over_the_bus_gets_the_hubs_decision",
        "a_new_connection_and_another_hub_are_new_generations",
        "only_its_own_notices_are_changes_and_a_refusal_keeps_its_code", package="orbit-ai-forwarder"),
    "agent calls and logs": BusSuite(
        ("executor::calls::", "executor::logs::", "executor::database::", "executor::bus::",
         "executor::hub_switch::bus_tests::"),
        ("executor::calls::tests::the_real_handler_answers_a_request_from_the_bus_and_opens_no_bad_log",
         "executor::logs::controller::tests::a_stream_of_its_own_follows_a_log_and_says_when_it_went_away",
         "executor::logs::controller::tests::a_dropped_stream_ends_its_source_and_a_node_serves_only_so_many",
         "executor::database::object_tests::an_object_is_received_over_the_bus_chunk_by_chunk",
         "executor::database::object_tests::a_dump_is_read_over_the_bus_for_an_import",
         "executor::bus::tests::progress_goes_over_the_bus_in_order_and_never_holds_up_the_order",
         "executor::hub_switch::bus_tests::hub_switch_vpn_and_broker_orders_mean_the_same_over_each_transport",
         "executor::hub_switch::bus_tests::hub_switch_confirmation_needs_the_hub_and_the_prepared_step_and_counts_once",
         "executor::hub_switch::bus_tests::hub_switch_rolls_back_at_the_deadline_with_both_ways_gone"),
        target=AGENT_BINARY),
    "agent settings": BusSuite(
        ("egress_policy::", "observer::websocket_apps::", "ai_forwarder::", "github_credentials::", "wake::"),
        ("egress_policy::tests::egress_over_the_bus_is_read_again_after_a_notice_and_after_a_missed_one",
         "observer::websocket_apps::tests::"
         "websocket_apps_over_the_bus_follow_notices_and_reconnects_without_a_nats_dial",
         "ai_forwarder::tests::model_forwarding_over_the_bus_follows_notices_and_reconnects",
         "github_credentials::tests::github_credentials_are_relayed_over_the_bus_and_stay_secret",
         "wake::idle::tests::the_hub_says_over_the_bus_whether_an_instance_may_sleep",
         "wake::tests::a_power_notice_goes_over_the_bus_until_the_hub_took_it"),
        # The modules of the macOS forwarder and of its role end in the same words.
        target=AGENT_BINARY, skip=("mac_ai_forwarder::", "executor::roles::")),
    "agent reports": BusSuite(
        ("observer::state::", "schedule_reports::", "process_states::"),
        ("observer::state::tests::state_goes_over_the_bus_whole_at_each_connect_above_all_that_came_before",
         "observer::state::tests::seq_is_monotonic_within_one_boot",
         "schedule_reports::tests::an_unconfirmed_run_goes_over_the_bus_again_and_counts_once",
         "process_states::tests::an_answer_lost_with_its_connection_holds_up_no_report_over_the_next_one",
         "process_states::tests::a_report_that_the_hub_did_not_take_goes_out_again_before_the_next_look"),
        target=AGENT_BINARY),
    "agent firewall": BusSuite(
        ("executor::firewall::confirm::",),
        ("executor::firewall::confirm::tests::a_changed_firewall_is_confirmed_over_a_new_bus_connection_alone",),
        target=AGENT_BINARY),
    # What the Hub itself makes of the agent's reports.
    "hub state": BusSuite(
        ("presence::tests::a_node_", "bus_link::tests::a_node_is_certified_"),
        ("presence::tests::a_node_that_reconnects_to_the_bus_is_taken_at_its_word_again",
         "presence::tests::a_node_reports_over_the_bus_and_its_former_put_never_comes_back",
         "bus_link::tests::a_node_is_certified_only_once_its_agent_moved_to_the_identity"),
        package="orbit-hub-core"),
}


def agent_bus_step(name: str, suite: BusSuite) -> Step:
    first, *others = suite.modules
    argv = [*orbit_cargo(), "test", "--locked", "-p", suite.package, *suite.target, first, "--", *others,
            "--test-threads=4", *(arg for part in suite.skip for arg in ("--skip", part)),
            *(("--ignored",) if suite.nats else ())]
    env, needs = {"CARGO_INCREMENTAL": "0"}, ""
    if suite.nats:
        if server := os.environ.get("ORBIT_TEST_NATS_SERVER") or shutil.which("nats-server"):
            env["ORBIT_TEST_NATS_SERVER"] = server
        else:
            # A missing tool, so a strict run fails: without the comparison the proof is not whole.
            needs = "nats-server (ORBIT_TEST_NATS_SERVER)"
    return Step("orbit", f"{AGENT_BUS_PROOF_LABEL} {name}", ".", argv, env, needs=needs)


def add_agent_bus_proof(paths: list[str], steps: list[Step]) -> None:
    """Run the agent bus proof when a bus module changed, before the deferred `test` step."""
    if AGENT_BUS_PROOF_INPUTS.isdisjoint(paths):
        return
    at = next((i for i, s in enumerate(steps) if (s.group, s.label) == ("orbit", "test")), len(steps))
    steps[at:at] = [agent_bus_step(name, suite) for name, suite in AGENT_BUS_PROOF_SUITES.items()]


PROVIDER_PROOF_SUITES = ("ai-router-release", "managed-cli")
GENERATED_API = {f"{surfaces.HUB_API}/{name}" for name in
                 ("src/types.rs", "src/ops.rs", "tests/pin.rs", "operations.txt")}


OTHER_WORKSPACES = ("conn/", "contracts/", "apps/")


def workspace_members_and_excludes(cwd: str) -> tuple[list[tuple[str, str]], list[str]]:
    """Return ([(member_rel_to_root, package_name), ...], [excluded_rel_to_root, ...]) for `cwd`."""
    ws_root = ROOT if cwd == "." else ROOT / cwd
    manifest_path = ws_root / "Cargo.toml"
    if not manifest_path.is_file():
        return [], []
    manifest = ci_plan.read_toml(manifest_path)
    ws = manifest.get("workspace", {})

    excluded_paths: list[Path] = []
    excluded_rels: list[str] = []
    for pat in ws.get("exclude", ()):
        for match in sorted(ws_root.glob(pat)):
            if match.is_dir():
                resolved = match.resolve()
                excluded_paths.append(resolved)
                excluded_rels.append(match.relative_to(ROOT).as_posix())

    member_paths: list[Path] = []
    if "package" in manifest:
        member_paths.append(ws_root)
    for pat in ws.get("members", ()):
        for match in sorted(ws_root.glob(pat)):
            if match.is_dir() and (match / "Cargo.toml").is_file():
                resolved = match.resolve()
                if resolved not in excluded_paths and not any(ex in resolved.parents for ex in excluded_paths):
                    member_paths.append(match)

    seen: set[str] = set()
    members: list[tuple[str, str]] = []
    for member_dir in member_paths:
        rel = "." if member_dir == ROOT else member_dir.relative_to(ROOT).as_posix()
        if rel in seen:
            continue
        seen.add(rel)
        pkg_manifest = manifest if member_dir == ws_root else ci_plan.read_toml(member_dir / "Cargo.toml")
        pkg_name = pkg_manifest.get("package", {}).get("name")
        if isinstance(pkg_name, str) and pkg_name:
            members.append((rel, pkg_name))
    members.sort(key=lambda item: len(item[0]), reverse=True)
    return members, excluded_rels


def rustfmt_config_changed(cwd: str, paths: list[str], excluded: list[str]) -> bool:
    """Whether any changed path is a rustfmt.toml/.rustfmt.toml at, above, or inside `cwd`'s workspace scope."""
    cur = Path(cwd)
    ancestors = {"." if cur == Path(".") else cur.as_posix()}
    for parent in cur.parents:
        ancestors.add("." if parent == Path(".") else parent.as_posix())
    for p in paths:
        folder, _, name = p.rpartition("/")
        if name not in ("rustfmt.toml", ".rustfmt.toml"):
            continue
        folder = folder or "."
        if folder in ancestors:
            return True
        if any(p == ex or p.startswith(ex + "/") for ex in excluded):
            continue
        if cwd == ".":
            if not p.startswith(OTHER_WORKSPACES):
                return True
        elif p.startswith(cwd + "/"):
            return True
    return False


def workspace_fmt_packages(cwd: str, paths: list[str]) -> list[str] | None:
    """Sorted unique Cargo package names in workspace `cwd` with changed `.rs` files.
    Returns None when full workspace `cargo fmt` must run (rustfmt config changed, workspace
    root Cargo.toml changed, or an unmapped `.rs` file inside `cwd`'s scope changed)."""
    members, excluded = workspace_members_and_excludes(cwd)
    if not members:
        return None
    if rustfmt_config_changed(cwd, paths, excluded):
        return None
    ws_manifest = "Cargo.toml" if cwd == "." else f"{cwd}/Cargo.toml"
    if ws_manifest in paths:
        return None
    packages: set[str] = set()
    for p in sorted(set(paths)):
        if not p.endswith(".rs"):
            continue
        if cwd == ".":
            if p.startswith(OTHER_WORKSPACES):
                continue
        elif not p.startswith(cwd + "/"):
            continue
        if any(p == ex or p.startswith(ex + "/") for ex in excluded):
            continue
        matched = None
        for member_rel, pkg_name in members:
            if member_rel == "." or p.startswith(member_rel + "/"):
                matched = pkg_name
                break
        if matched is None:
            if checkout_file(p):
                return None
            continue
        packages.add(matched)
    return sorted(packages)


def will_run_locally_on_linux(s: Step, keep_contracts: bool = False) -> bool:
    if s.deferred or s.needs or s.group == ALWAYS:
        return False
    if (s.group, " ".join(s.argv)) in TASK_CHECK_DEFERRED:
        return False
    if (s.group, s.label) in LINUX_TASK_CHECK_DEFERRED_STEPS:
        return keep_contracts and (s.group, s.label) in LINUX_CONTRACTS_SHAPE_STEPS
    return True


def scope_task_check_fmt(paths: list[str], steps: list[Step]) -> list[Step]:
    """Scope workspace-wide `cargo fmt --all -- --check` (and conn-server fast-lint fmt) to changed
    Cargo packages in Linux --task-check mode. Keeps full cargo fmt when rustfmt config, workspace
    Cargo.toml, or an unmapped `.rs` file changed."""
    keep_contracts = any(exporter_shape_input(p) for p in paths)
    out: list[Step] = []
    for idx, s in enumerate(steps):
        if s.deferred:
            out.append(s)
            continue
        if s.argv == ["cargo", "fmt", "--all", "--", "--check"]:
            pkgs = workspace_fmt_packages(s.cwd, paths)
            if pkgs is None:
                out.append(s)
            elif not pkgs:
                # Omit fmt when zero workspace `.rs` files changed, unless it is the only runnable step left.
                if not any(will_run_locally_on_linux(other, keep_contracts) for other in (*out, *steps[idx + 1:])):
                    out.append(s)
            else:
                out.append(Step(s.group, s.label, s.cwd, ["cargo", "fmt", *package_args(pkgs), "--", "--check"],
                                dict(s.env), s.needs, s.kind, list(s.strict_argv), s.deferred))
        elif s.group == "conn-server" and s.argv == ["tools/check.sh", "--group", "rust"]:
            pkgs = workspace_fmt_packages(s.cwd, paths)
            if pkgs is not None:
                value = "__NONE__" if not pkgs else " ".join(pkgs)
                s.env = {**s.env, "CONN_SERVER_FMT_PACKAGES": value}
            out.append(s)
        else:
            out.append(s)
    return out


def scope_linux_steps(paths: list[str], steps: list[Step], info: dict, *, graphs, workspace,
                      trusted=frozenset()) -> list[Step]:
    graphs = graphs if graphs is not None else _root_graphs
    sel = surfaces.select(set(paths), ROOT, graphs)
    if info.get("orbit_packages"):
        narrow_orbit(sel.orbit_paths, steps, info, workspace if workspace is not None else _root_workspace())

    # Don't remove a downstream check independently selected by another input (including shared contracts).
    conn = {p for p in paths if p.startswith("conn/")}
    if conn and conn <= GENERATED_API:
        other = surfaces.select(set(paths) - conn, ROOT, graphs)
        if not (other.core or other.server or other.ios or other.server_release):
            for step in steps:
                if step.group in ("conn-core", "conn-server", "conn-ios") and not step.needs:
                    step.deferred = DEFERRED_REASON

    # The hosted bindings job omits UniFFI for Swift-only changes. Indirect Rust changes
    # (crates conn-ffi depends on) defer UniFFI binding checks to hosted conn-ios CI.
    if not sel.ios_rust:
        steps = [s for s in steps if s.deferred or (s.group, s.label) != ("conn-ios", "UniFFI bindings current")]
    elif not any(p.startswith(("conn/crates/conn-ffi/", "conn/apps/ios/")) for p in paths):
        for step in steps:
            if not step.deferred and (step.group, step.label) == ("conn-ios", "UniFFI bindings current"):
                step.deferred = DEFERRED_REASON
    tools = {
        ("hub-inventory", "unit tests"): "tools/ci-plan/gate_names.py" in trusted or any(
            surfaces.match(p, pattern) for p in paths for pattern in surfaces.HUB_INVENTORY_TOOLS),
        ("orbit-docs", "flows unit tests"): any(p.startswith("docs/flows/") and p.endswith(".py") for p in paths),
        ("orbit-docs", "flow renderer test"): any(
            p.startswith("tools/sequence-diagram/") or p in surfaces.CONN_RENDERER_FILES
            or p in ("docs/flow.js", "docs/sequence-diagram.js", "docs/flows/render_test.mjs") for p in paths),
        **{("provider-proofs", f"{name} unit tests"): any(p.startswith("tools/provider-proofs/") for p in paths)
           for name in PROVIDER_PROOF_SUITES},
        ("conn-ios", "iOS script tests"): any(p.startswith("conn/apps/ios/scripts/") for p in paths),
    }
    for step in list(steps):
        if step.deferred:
            continue
        if not tools.get((step.group, step.label), True):
            step.deferred = DEFERRED_REASON
    # fast-lint skips release tools; run them directly (~0.3s) whenever release tools or their workflows changed.
    if (sel.release_tools or any(p.startswith(surfaces.RELEASE_TOOL_WORKFLOWS) for p in trusted)) \
            and not any(s.group == "conn-server-release-tools" and not s.deferred for s in steps):
        steps.append(release_tools_step())
    return scope_task_check_fmt(paths, steps)


def linux_task_check_steps(paths: list[str], steps: list[Step], info: dict, *, graphs=None, workspace=None) -> list[Step]:
    """Scope trusted selector edits before narrowing the directly selected checks."""
    if not info.get("full"):
        return scope_linux_steps(paths, steps, info, graphs=graphs, workspace=workspace)
    if len(paths) > surfaces.LARGE_DIFF:
        return steps
    trusted = {p for p in paths if full_trusted(p)}
    # surfaces also lists trusted monorepo/ files as unknown top-level paths. Allow only that
    # overlap, and require every full reason to be accounted for by those two rules.
    unknown = set(info["conservative"])
    if (not trusted or unknown - trusted or any(not p.startswith("monorepo/") for p in unknown)
            or len(info["full"]) != len(trusted) + len(unknown)):
        return steps

    direct_paths = [p for p in paths if p not in trusted]
    kept, direct = [], {}
    if direct_paths:
        kept, direct = plan(direct_paths, graphs=graphs, workspace=workspace)
        if direct["full"] or direct["conservative"]:
            return steps

    # Keep the full CI reasons, but show the package scopes of the local commands.
    for key in ("orbit_packages", "conn_core", "panels"):
        info[key] = direct.get(key, [])

    scoped = {(s.group, s.label) for s in kept}
    if (any(p.startswith(surfaces.RELEASE_TOOL_WORKFLOWS) for p in paths)
            and ("conn-server-release-tools", "release tools") not in scoped):
        kept.append(release_tools_step())
    groups = {"tooling", "release-selection"}
    if any(surfaces.hub_inventory_input(p, ROOT) or p == "tools/ci-plan/gate_names.py" for p in paths):
        groups.add("hub-inventory")
    if any(surfaces.proofs_offline_input(p) for p in paths):
        groups.add("proofs")
    # List the local checks first so the receipt cap doesn't hide them behind deferred steps.
    deferred = []
    for s in steps:
        if (s.group, s.label) in scoped:
            continue
        if s.group in groups:
            kept.append(s)
        else:
            s.deferred = DEFERRED_REASON
            deferred.append(s)
    return scope_linux_steps(direct_paths, kept, info, graphs=graphs, workspace=workspace, trusted=trusted) + deferred


def task_check_profile(steps: list[Step], paths: list[str] | tuple[str, ...] = ()) -> list[Step]:
    """The task check's selection. On Linux: keep fast fmt/clippy/fast-lint/static validators,
    add_direct_tests' steps, add_fast_contract_checks' steps, the Hub API contract, and (when exporter
    or OpenAPI inputs change) the contracts workspace's tests and exporter shape proofs local, and defer
    heavy Rust test suites, flows and musl release builds to Hosted CI.
    On a Mac: defer checks outside MAC_TASK_CHECK_GROUPS and MAC_TASK_CHECK_STEPS. Either way a
    step this platform cannot run stays inapplicable with its own reason: there is nothing here to defer."""
    keep_contracts = not IS_MAC and any(exporter_shape_input(p) for p in paths)
    extra_deferred: list[Step] = []
    for s in steps:
        if s.needs and s.kind == "platform":
            continue
        if IS_MAC:
            if (s.group, s.label) == ("conn-desktop", "test"):
                # Local clippy covers all test targets. The GPUI desktop job runs them on macOS.
                s.deferred = DEFERRED_REASON
            elif not mac_task_check_step(s):
                s.deferred = MAC_DEFERRED_REASON
        elif s.deferred:
            continue
        elif s.group == "conn-server" and s.argv == ["tools/check.sh", "--group", "rust"]:
            s.label = "tools/check.sh --group fast-lint"
            s.argv = ["tools/check.sh", "--group", "fast-lint"]
            extra_deferred.append(Step("conn-server", "tools/check.sh --group rust", s.cwd,
                                       ["tools/check.sh", "--group", "rust"], deferred=DEFERRED_REASON))
        elif keep_contracts and (s.group, s.label) in LINUX_CONTRACTS_SHAPE_STEPS:
            continue
        elif ((s.group, " ".join(s.argv)) in TASK_CHECK_DEFERRED
              or (s.group, s.label) in LINUX_TASK_CHECK_DEFERRED_STEPS):
            s.deferred = DEFERRED_REASON
    steps.extend(extra_deferred)
    return steps


def mac_all_deferred(results: list[dict]) -> bool:
    """Whether a macOS --task-check run that executed nothing is still honest: at least one step was deferred to hosted
    Linux CI, and no step a Mac should run was blocked. Only a Linux-only platform step (`needs` "linux ...", which
    hosted Linux CI runs) may sit beside the deferred ones; a step that needs macOS, Swift, Xcode or any other missing
    tool or service fails the run closed."""
    deferred = any(r["result"] == "skipped" and "reason" in r for r in results)
    blocked = any(r["result"] in ("inapplicable", "skipped") and "reason" not in r
                  and not str(r.get("needs", "")).startswith("linux") for r in results)
    return deferred and not blocked


def print_plan(steps: list[Step], info: dict) -> None:
    print(json.dumps(info, indent=2))
    for s in steps:
        tag = f"SKIP ({s.deferred})" if s.deferred else f"SKIP (needs {s.needs})" if s.needs else "    "
        print(f"{tag:>18}  [{s.group}] {s.label}: (cd {s.cwd} && {' '.join(s.argv)})")


# ---------------------------------------------------------------- standalone commands


def cmd_workspaces() -> int:
    failed = 0
    before = {p: digest(p) for p in LOCKFILES}
    for folder in WORKSPACE_DIRS:
        start = time.monotonic()
        r = subprocess.run(["cargo", "metadata", "--locked", "--format-version", "1"], cwd=ROOT / folder, capture_output=True, text=True)
        secs = time.monotonic() - start
        toolchain = subprocess.run(["rustc", "--version"], cwd=ROOT / folder, capture_output=True, text=True).stdout.split()[1:2]
        if r.returncode == 0:
            data = json.loads(r.stdout)
            print(f"PASS  {folder:45} {secs:5.1f}s  rustc {toolchain[0] if toolchain else '?'}  "
                  f"{len(data['workspace_members']):3} members  {len(data['packages']):4} packages")
        else:
            failed += 1
            print(f"FAIL  {folder:45} {secs:5.1f}s\n{r.stderr.strip()[-2000:]}")
    for p, d in before.items():
        if digest(p) != d:
            failed += 1
            print(f"FAIL  {p} changed")
    return 1 if failed else 0


def verify_import(repo: Path, record: dict) -> dict[str, bool]:
    """The import snapshot's checks. They read only commits and trees in `repo`, so they run offline
    and need neither Conn's history nor its tags: the snapshot commit adds Conn's pinned tree as
    conn/ to the Orbit base, its only parent, and the history has no root the Orbit base lacks."""

    def out(*args: str) -> str:
        done = subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True)
        return done.stdout.strip() if done.returncode == 0 else ""

    def ancestor(a: str, b: str) -> bool:
        return subprocess.run(["git", "-C", str(repo), "merge-base", "--is-ancestor", a, b],
                              capture_output=True).returncode == 0

    snapshot, base = record["snapshot"]["commit"], record["snapshot"]["parent"]
    conn = f"040000 tree {record['conn']['tree']}\tconn"
    rest = [line for line in out("ls-tree", snapshot).splitlines() if line != conn]
    roots = sorted(out("rev-list", "--max-parents=0", base).split())
    return {
        # A shallow history's cut-off commits would look like roots.
        "the history is complete (not shallow)": out("rev-parse", "--is-shallow-repository") == "false",
        "the snapshot is in HEAD's history": ancestor(snapshot, "HEAD"),
        "the snapshot's only parent is the Orbit base": out("rev-parse", f"{snapshot}^@") == base,
        "the Orbit source pin is in the base's history": ancestor(record["orbit"]["commit"], base),
        "conn/ in the snapshot is Conn's pinned tree": out("rev-parse", f"{snapshot}:conn") == record["conn"]["tree"],
        "the rest of the snapshot is the base's tree": bool(rest) and rest == out("ls-tree", base).splitlines(),
        # Merging a branch that still carries Conn's history would add Conn's root commits.
        "HEAD's history has only the Orbit base's roots": bool(roots) and sorted(out("rev-list", "--max-parents=0", "HEAD").split()) == roots,
    }


def cmd_verify_import() -> int:
    checks = verify_import(ROOT, IMPORT)
    snapshot = IMPORT["snapshot"]["commit"]
    if checks["the snapshot is in HEAD's history"]:
        later = git("log", "--format=%h %s", f"{snapshot}..HEAD", "--", "conn").splitlines()
        print(f"commits changing conn/ after the snapshot: {len(later)}")
    for name, ok in checks.items():
        print(f"{'PASS' if ok else 'FAIL'}  {name}")
    return 0 if all(checks.values()) else 1


def operation_ids(doc: dict) -> dict[str, tuple[str, str]]:
    out = {}
    for path, item in doc.get("paths", {}).items():
        for method, op in item.items():
            if isinstance(op, dict) and "operationId" in op:
                out[op["operationId"]] = (method.upper(), path)
    return out


SHARED_OPERATIONS = "contracts/hub-shared-operations"
OPERATION_ID = re.compile(r'\boperation_id:\s*"([^"]+)"')


def shared_operation_ids() -> set[str]:
    """The operation ids defined in Rust in the shared contract crate (`operation_id: "..."`)."""
    return {m for path in sorted((ROOT / SHARED_OPERATIONS / "src").rglob("*.rs"))
            for m in OPERATION_ID.findall(path.read_text())}


INVENTORY = "contracts/hub_inventory.py"


def load_inventory_module():
    spec = importlib.util.spec_from_file_location("hub_inventory", ROOT / INVENTORY)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def cmd_api_drift(catalogue: Path | None = None) -> int:
    """conn-hub-api's operation list against the document Orbit's Hub serves, docs/openapi.json.

    Generated and `contract` ids must be served, and `unsupported` ids must not be. Nothing pins the
    whole document's sha256: the generator's `--check` proves src/ is current. A `contract <id>` is defined once in Rust in contracts/hub-shared-operations (the Hub answers
    from it and the exporter writes it into the document), so its definition must name that id. contracts/check-hub-api.sh proves the same
    from the served bytes; the generator checks each contract's method and path."""
    api = ROOT / "conn/apps/server/crates/conn-hub-api"
    document = ROOT / "docs/openapi.json"
    raw = document.read_bytes()
    digest = hashlib.sha256(raw).hexdigest()
    orbit = operation_ids(json.loads(raw))
    generated, contract, unsupported, gaps, problems = [], [], [], [], []
    for line in (api / "operations.txt").read_text().splitlines():
        body, _, comment = line.partition("#")
        words = body.split()
        if not words:
            continue
        if len(words) != (2 if words[0] in ("unsupported", "contract") else 1):
            problems.append(f"operations.txt: cannot read {line.strip()!r}")
            continue
        if words[0] == "unsupported":
            unsupported.append(words[1])
            if comment.strip().startswith("GAP:"):
                gaps.append((words[1], comment.strip().removeprefix("GAP:").strip()))
        elif words[0] == "contract":
            contract.append(words[1])
        else:
            generated.append(words[0])
    defined = shared_operation_ids()
    print(f"document: {document.relative_to(ROOT)} sha256 {digest}")
    print(f"generated: {len(generated)}; contract ({SHARED_OPERATIONS}): {len(contract)}; "
          f"unsupported: {len(unsupported)}, of them still called by Conn (GAP): {len(gaps)}; "
          f"listed: {len(generated) + len(contract) + len(unsupported)}")
    for op in contract:
        print(f"   CONTRACT {op}: {' '.join(orbit[op]) if op in orbit else 'not served'}")
    for op, why in gaps:
        print(f"   GAP {op}: {why}")
    listed = generated + contract + unsupported
    problems += [f"operations.txt lists {o} twice" for o in sorted({o for o in listed if listed.count(o) > 1})]
    problems += [f"generated but not served: {o}" for o in generated if o not in orbit]
    problems += [f"contract but not served: {o}" for o in contract if o not in orbit]
    problems += [f"contract but not defined in {SHARED_OPERATIONS}: {o}" for o in contract if o not in defined]
    problems += [f"unsupported but served: {o} {orbit[o]}" for o in unsupported if o in orbit]
    # The joined inventory of every Hub operation (contracts/hub_inventory.py): counts here, the full JSON from
    # its `report`. Without a catalogue it checks the document against the registering source; with the one the
    # Hub's route export test wrote, against the real router too.
    inventory = load_inventory_module()
    try:
        joined, inventory_problems = inventory.build(ROOT, document, catalogue, False)
    except inventory.InputError as error:
        print(f"   ERROR inventory: {error}")
        return 2
    for line in inventory.summary_lines(joined):
        print(line)
    problems += [f"inventory: {p}" for p in inventory_problems]
    for problem in problems:
        print(f"   FAIL {problem}")
    return 1 if problems else 0


MD_LINK = re.compile(r"\]\(\s*<?([^)\s>]+)>?(?:\s+\"[^\"]*\")?\s*\)|^\s*\[[^\]]+\]:\s*<?(\S+?)>?(?:\s|$)", re.M)
FENCE = re.compile(r"^(```|~~~).*?^\1[^\n]*$", re.M | re.S)


def relative_links(file: str, text: str) -> list[tuple[str, str]]:
    """(link, repository path it names) for each relative link outside fenced code."""
    out = []
    for m in MD_LINK.finditer(FENCE.sub("", text)):
        link = m[1] or m[2]
        target = link.split("#", 1)[0].split("?", 1)[0]
        if not target or re.match(r"^[a-z][a-z0-9+.-]*:", target, re.I) or target.startswith("/"):
            continue  # an anchor, a URL or a site route
        out.append((link, os.path.normpath(os.path.join(os.path.dirname(file), target)).replace(os.sep, "/")))
    return out


def link_checked(path: str) -> bool:
    """Exempt prose or a repository AGENTS.md: no CI job reads it, so cmd_prose is its check."""
    return surfaces.is_prose(path) or path in surfaces.AGENT_INSTRUCTIONS


def prose_only(paths: list[str]) -> bool:
    """At least one path, and only ones cmd_prose checks."""
    return bool(paths) and all(link_checked(p) for p in paths)


AGENT_INSTRUCTION_BYTES = 8 * 1024  # per file: agents read these on every task


def checkout_file(path: str) -> bool:
    """Whether `path` is a present file of the checkout itself. One reached through a symlink, its own or a folder's,
    is another file, perhaps outside the checkout: the checks below never read it."""
    file = ROOT / path
    return file.is_file() and file.resolve() == ROOT.resolve() / path


def oversized_instructions(paths: list[str]) -> list[str]:
    """A problem for each present AGENTS.md, at any depth, over the size limit."""
    problems = []
    for path in sorted(set(paths)):
        file = ROOT / path
        if file.name != "AGENTS.md" or not checkout_file(path):
            continue
        size = file.stat().st_size
        if size > AGENT_INSTRUCTION_BYTES:
            problems.append(f"{path}: {size} bytes, over the {AGENT_INSTRUCTION_BYTES}-byte limit for agent instructions")
    return problems


def cmd_prose(paths: list[str]) -> int:
    """The check of the exempt prose and the AGENTS.md files: a present file's relative links resolve
    and it has no conflict markers; an AGENTS.md is within its size limit; a deleted file is linked from
    no tracked Markdown. Refuses any other path."""
    if not prose_only(paths):
        other = [p for p in paths if not link_checked(p)]
        print(f"FAIL  not exempt prose: {', '.join(other) or '(no path)'}")
        return 2
    problems = oversized_instructions(paths)
    markdown = None
    for path in sorted(set(paths)):
        if checkout_file(path):
            text = (ROOT / path).read_text()
            if re.search(r"^(<{7}|>{7})( |$)|^={7}$", text, re.M):
                problems.append(f"{path}: conflict marker")
            for link, target in relative_links(path, text):
                if target.startswith("../") or not (ROOT / target).exists():
                    problems.append(f"{path}: broken link {link}")
            continue
        if (ROOT / path).is_file():
            print(f"   SKIP {path}: reached through a symlink, not read")
            continue
        if markdown is None:
            markdown = [p for p in git("ls-files", "-z", "*.md", "*.mdx").split("\0") if p and checkout_file(p)]
        for source in markdown:
            for link, target in relative_links(source, (ROOT / source).read_text(errors="replace")):
                if target == path:
                    problems.append(f"{source}: links to deleted {path} ({link})")
    for problem in problems:
        print(f"   FAIL {problem}")
    print(f"{len(set(paths))} prose path(s), {len(problems)} problem(s)")
    return 1 if problems else 0


def cmd_bun_version(pin: str) -> int:
    bun = os.environ.get("CONN_BUN", "bun")
    found = subprocess.run([bun, "--version"], capture_output=True, text=True).stdout.strip() if shutil.which(bun) else ""
    if found != pin:
        print(f"needs bun {pin}, found {found or 'none'}; set CONN_BUN to a bun {pin} binary")
        return 1
    return 0


def ensure_metadata_cargo() -> None:
    """Standalone plans and their tests can run outside task-check.sh without rustup on PATH."""
    if shutil.which("cargo"):
        return
    cargo_bin = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo") / "bin"
    if cargo_bin.is_absolute() and shutil.which("cargo", path=str(cargo_bin)):
        os.environ["PATH"] = os.pathsep.join([*os.get_exec_path(), str(cargo_bin)])


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    for name in ("plan", "run"):
        p = sub.add_parser(name)
        g = p.add_mutually_exclusive_group()
        g.add_argument("--diff", help="A..B commit range")
        g.add_argument("--since", metavar="A", help="commits since A plus uncommitted changes, untracked files included")
        g.add_argument("--paths", nargs="+")
        g.add_argument("--worktree", action="store_true", help="uncommitted changes only")
        p.add_argument("--task-check", action="store_true",
                       help="monorepo/task-check.sh's profile: skip the steps hosted CI runs (TASK_CHECK_DEFERRED; "
                            "on a Mac defer checks outside the local profile)")
        if name == "run":
            p.add_argument("--report", help="write the outcome and step results as JSON, also on a setup failure")
            p.add_argument("--group", action="append", help="run only these groups")
            p.add_argument("--strict", action="store_true",
                           help="task checks: fail a missing tool, an empty selection or no executed step")
    sub.add_parser("workspaces")
    sub.add_parser("verify-import")
    ad = sub.add_parser("api-drift")
    ad.add_argument("--catalogue", type=Path,
                    help="the route catalogue the Hub's export test wrote ($ORBIT_ROUTE_EXPORT), to join the real router")
    pr = sub.add_parser("prose", help="links in exempt standalone prose and AGENTS.md files, and the latter's size "
                                      "(a prose-only change's check)")
    pr.add_argument("paths", nargs="*")
    bv = sub.add_parser("bun-version")
    bv.add_argument("pin", nargs="+", help="every pin must be the same version, and bun --version that one")
    sub.add_parser("typescript", help="contracts/typescript/check.sh with its pinned Bun; CI's panels lane")
    pn = sub.add_parser("panels", help="run the steps for these panel folders (relative to conn/); CI's panel job")
    pn.add_argument("folders", nargs="*")
    args = ap.parse_args()
    if args.cmd == "plan":
        ensure_metadata_cargo()
    if args.cmd == "workspaces":
        return cmd_workspaces()
    if args.cmd == "verify-import":
        return cmd_verify_import()
    if args.cmd == "api-drift":
        return cmd_api_drift(args.catalogue)
    if args.cmd == "bun-version":
        if len(set(args.pin)) != 1:
            print(f"bun pins differ: {', '.join(args.pin)}; the lane installs one Bun")
            return 1
        return cmd_bun_version(args.pin[0])
    if args.cmd == "typescript":
        return run_steps(typescript_steps(), None)
    if args.cmd == "prose":
        return cmd_prose(args.paths)
    if args.cmd == "panels":
        unknown = [f for f in args.folders if not (ROOT / "conn" / f / "package.json").is_file()]
        if unknown:
            print(f"not a panel package: {', '.join(unknown)}")
            return 2
        return run_steps(panel_steps(args.folders), None)
    report = getattr(args, "report", None)
    try:
        return plan_and_run(args, report)
    except Exception as error:  # noqa: BLE001  An unexpected error is never a check verdict.
        import traceback
        traceback.print_exc()
        return early_failure(report, "internal", f"check.py failed: {type(error).__name__}: {error}")


def plan_and_run(args: argparse.Namespace, report: str | None) -> int:
    try:
        paths = changed_paths(args)
    except subprocess.CalledProcessError as error:
        detail = os.fsdecode(error.stderr or "")
        return early_failure(report, "range", f"cannot read the changed paths: {detail.strip() or error}")
    if getattr(args, "strict", False) and not paths:
        return early_failure(report, "range", "the range changes no path: nothing to check")
    # A prose-only change checks this in its prose step. Beside anything else it can only fail the run: as a passing
    # step it would count as the executed check that a strict run needs.
    if args.cmd == "run" and not prose_only(paths) and (problems := oversized_instructions(paths)):
        for problem in problems:
            print(f"FAIL  {problem}")
        return write_report(report, [{"group": "prose", "step": "agent instruction sizes", "result": "failed",
                                      "failure": "check", "message": "; ".join(problems)}])
    task_check = getattr(args, "task_check", False)
    start = time.monotonic()
    try:
        steps, info = plan(paths)
        if task_check:
            if IS_LINUX:
                steps = linux_task_check_steps(paths, steps, info)
                add_direct_tests(paths, steps, info)
                add_fast_contract_checks(paths, steps)
                add_agent_bus_proof(paths, steps)
            steps = task_check_profile(steps, paths)
            info["deferred"] = [f"[{s.group}] {s.label}" for s in steps if s.deferred]
        steps = always_steps() + steps
    except FileNotFoundError as error:
        return early_failure(report, "plan", f"cannot plan the checks: missing {error.filename}")
    except subprocess.CalledProcessError as error:
        return early_failure(report, "plan",
                             f"cannot plan the checks: {' '.join(map(str, error.cmd))} exited {error.returncode}")
    plan_seconds = round(time.monotonic() - start, 3)
    if args.cmd == "plan":
        print_plan(steps, {**info, "plan_seconds": plan_seconds})
        return 0
    if args.group:
        steps = [s for s in steps if s.group in args.group]
    print(f"PLAN  selected checks in {plan_seconds}s", flush=True)
    return run_steps(steps, report, args.strict, task_check, plan_seconds if task_check and IS_LINUX else None)

if __name__ == "__main__":
    sys.exit(main())
