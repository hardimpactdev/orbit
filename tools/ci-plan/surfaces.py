"""Which checks a change needs, for both products: the one selector CI and agents share.

`plan.py` keeps Orbit's package and release planning for the root workspace. This module maps
every changed path to the surfaces it can affect, across both products:

- Conn's Cargo workspaces through their resolved `cargo metadata` graphs, read from each
  workspace's own directory (its toolchain and `.cargo/config.toml` apply). Path dependencies
  cross workspaces (core uses server crates, Desktop uses core crates, decode-check uses
  `conn-ws`), so dependents are followed over the union of the graphs, keyed by package folder.
- Explicit edges that no Cargo graph shows: schema inputs, the SDK host, panels, shared fixtures
  and the CI definitions themselves.
- Unknown paths are conservative: an unknown path inside a Conn workspace selects that whole
  workspace (a deleted or renamed crate lands here), an unknown path elsewhere in `conn/` or a
  new top-level entry selects every check, and so does a change to the selector, the CI
  definitions or the import record (its prose guide, monorepo/README.md, excepted).

`monorepo/check.py` runs the same selection locally; CI runs it through `plan.py`.
"""

from __future__ import annotations

import ast
from collections import defaultdict, deque
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
import fnmatch
import json
import os
from pathlib import Path, PurePosixPath
import posixpath
import re
import subprocess
import tomllib

# A diff this large is treated as an import: every check runs, cold, and no earlier proof counts.
LARGE_DIFF = 3000


@dataclass(frozen=True)
class CargoWorkspace:
    key: str
    dir: str  # relative to the repository root
    # Every Cargo invocation for this workspace runs here so its toolchain and config apply.


# Conn's Cargo workspaces, longest folder first so the standalone ones inside the server win.
# Orbit's root workspace is planned by plan.py; it has no path edge to or from Conn
# (test_surfaces checks that against the real graphs).
CONN_WORKSPACES = (
    CargoWorkspace("conn-hub-api", "conn/apps/server/crates/conn-hub-api"),
    CargoWorkspace("conn-decode-check", "conn/apps/server/fixtures/decode-check"),
    CargoWorkspace("conn-server", "conn/apps/server"),
    CargoWorkspace("conn-desktop", "conn/apps/gpui"),
    CargoWorkspace("conn-core", "conn"),
)
PRIMARY = ("conn-core", "conn-desktop", "conn-server")  # with Orbit's root, the four primary graphs
WORKSPACE_FILES = {"Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "rust-toolchain",
                   "clippy.toml", ".clippy.toml", "rustfmt.toml", ".rustfmt.toml", "deny.toml"}
# Files whose effect reaches below their own workspace. rustfmt and clippy look upward for their
# config, and Cargo reads every .cargo/config.toml from the working directory up.
CONN_WIDE = {"conn/rustfmt.toml", "conn/clippy.toml", "conn/.cargo/config.toml", "conn/.cargo/config"}
# Checkout attributes reach every Conn file: every Conn check runs (Orbit's are unaffected).
CONN_ALL = {"conn/.gitattributes"}
SERVER_WIDE_PREFIXES = ("conn/apps/server/rust-toolchain.toml", "conn/apps/server/.cargo/",
                        "conn/apps/server/clippy.toml", "conn/apps/server/lints/")

# The CI definitions and the selector.
# Core orchestrator and selector changes run every check, cold. Individual called workflows run
# their own check job cold plus tooling; main-only apple-signing-inputs.yml and test_*.py suites
# under tools/ci-plan/ or monorepo/ run tooling (and always-on lint) without forcing a full cold run.
# Note: github.py keeps the full TRUSTED list unchanged so proof reuse stays strictly fail-closed.
FULL_TRUSTED_PREFIXES = (
    ".github/workflows/ci.yml",
    "tools/ci-plan/",
    "monorepo/",
)
TRUSTED_TEST_PREFIXES = (
    "tools/ci-plan/test_",
    "monorepo/test_",
)
SCOPED_WORKFLOWS = {
    ".github/workflows/apple-signing-inputs.yml": "tooling-only",
    ".github/workflows/conn-server-checks.yml": "conn-server-checks",
    ".github/workflows/conn-server-ci.yml": "conn-server-ci",
    ".github/workflows/conn-gpui-checks.yml": "conn-gpui",
    ".github/workflows/conn-checks.yml": "conn-checks",
    ".github/workflows/conn-ios-checks.yml": "conn-ios",
    ".github/workflows/macos-ipc.yml": "macos-ipc",
}
TRUSTED_PREFIXES = (
    ".github/workflows/ci.yml",
    *SCOPED_WORKFLOWS,
    "tools/ci-plan/",
    "monorepo/",
)
# The cross-product guide is prose inside monorepo/: no check, build or test reads it, and
# neither docs site includes it. Exact path only; every other monorepo/ file stays trusted.
TRUSTED_PROSE = ("monorepo/README.md",)

# Orbit's crates under `crates/` (including `crates/proto/` and `crates/hub-websockets/`) have
# no Cargo or file-read dependency from `conn/` (`contracts/check_boundaries.py` enforces that the
# two products meet only in `contracts/` and `docs/openapi.json`). Conn's NATS realtime contract is
# pinned by `contracts/realtime-auth.json` (picked up via `included_by`), so edits to `crates/proto/`
# or `crates/hub-websockets/` do not fan out to Conn core, GPUI, or iOS.
# Schema inputs: Orbit's API document, the shared fixtures both products decode, and the checker
# that proves them from served bytes to generated client (contracts/check-hub-api.sh).
SCHEMAS = ("docs/openapi.json",)
# With the gate scripts (contracts/check-hub-{api,negative,lib}.sh) and the Hub inventory,
# whose join of the real router's catalogue and negative proofs l and m run in the API job.
HUB_INVENTORY_TOOLS = ("contracts/hub_inventory.py", "contracts/test_hub_inventory.py",
                           "contracts/hub-inventory/**")
HUB_API_INPUTS = ("contracts/*.json", "contracts/check-hub-*.sh", *HUB_INVENTORY_TOOLS)
# The Orbit test that exports the real router's catalogue for that join (ORBIT_ROUTE_EXPORT).
CATALOGUE_EXPORT = "crates/hub/src/api/tests/route_inventory_tests.rs"
# contracts/ is its own Cargo workspace of wire crates (consumed by path from Conn's workspaces),
# with the dependency boundary check between all the workspaces.
CONTRACTS = CargoWorkspace("contracts", "contracts")
# The TypeScript bridge contract: no Cargo package, derived from docs/openapi.json and checked
# offline by its own check.sh (Node and the pinned Bun) in the panels lane. Every file in it,
# its README too, runs that check alone: it is cheap, and a change here never selects nothing.
TYPESCRIPT = "contracts/typescript/"
# The contracts workspace's standalone prose: no build, test or checker reads it (Cargo packages a
# crate's PROVENANCE.md but no source includes it). It selects no Conn check and is no Orbit
# package's test or release input (plan.py), so a contract crate's provenance releases nothing.
# The naming audit's list and handoff are the same: the always-on lint job reads the list on every change.
CONTRACTS_INERT = ("contracts/README.md", "contracts/*/PROVENANCE.md", "contracts/hub-inventory/*.md",
                   "contracts/naming-exceptions.json", "contracts/naming-handoff.md")
# The crates the document's derived slots come from: the definitions (hub-shared-operations, which Conn
# shares, and hub-operations, which only Orbit uses) and the offline exporter (hub-openapi) that
# writes them into docs/openapi.json. A change to either
# can change what the document must hold, so it runs every check of the document's consumers, not
# only their Cargo users: the Hub API contract (step 0 exports twice and compares, then the
# served bytes and their digest header, Orbit's fixture answers and conn-hub-api regenerated, and the
# exporter's check-shape.sh) and the TypeScript bridge's check. The exporter is in no product's
# Cargo graph, so it builds and releases nothing else.
DOCUMENT_SOURCES = ("contracts/hub-shared-operations/", "contracts/hub-operations/", "contracts/hub-openapi/")
# A Cargo package's top-level folders that only its own workspace builds: a path dependency
# compiles the library alone, so a change here reaches no user of the package.
NON_LIBRARY_TARGETS = {"tests", "benches", "examples"}
# Files outside contracts/typescript/ that its check reads: the document it exports from (step 1
# checks the export is current) and the shared fixture its runtime tests decode.
TYPESCRIPT_INPUTS = ("docs/openapi.json", "contracts/conn-session.json")
# conn-hub-api is standalone, and conn-orbit and conn-server use its library by path (no
# `gen`). Nothing pins the whole document's sha256, so a docs/openapi.json-only edit never changes
# library source (`src/types.rs`, `src/ops.rs`): when a consumed operation changes, its regenerated
# src/ is in the same diff. The document alone selects conn-hub-api's own contract checks
# (`conn-checks / api`) without fanning out to GPUI, iOS, or Conn Server. Any change to `src/`,
# `operations.txt`, `Cargo.toml`, etc. still seeds dependents.
HUB_API = "conn/apps/server/crates/conn-hub-api"
HUB_API_DOCUMENT = "docs/openapi.json"
# Swift-only and Python-script-only paths under conn/apps/ios/ that never require rebuilding
# conn-ffi Rust bindings or the iOS XCFramework (swiftc typechecks against ConnCore/Generated).
IOS_SWIFT_ONLY_PREFIXES = (
    "conn/apps/ios/Conn/",
    "conn/apps/ios/ConnTests/",
    "conn/apps/ios/ConnUITests/",
)
IOS_SCRIPT_ONLY_FILES = (
    "conn/apps/ios/scripts/check_project.py",
    "conn/apps/ios/scripts/thread-inventory-hub.test.mjs",
)

# The static Hub inventory: cheap Python, no build, so it runs on every change that can move a
# documented operation, a registered route or a Hub call (tooling's "Hub inventory" step).
# - contracts/hub-inventory/callers.py scans `roots` in its callers.json for Hub calls (Rust,
#   Swift, TypeScript, scripts, panel manifests), every Conn Rust file for a classified non-call's
#   symbol, and the files its rows name;
# - contracts/hub_inventory.py joins docs/openapi.json, the registering `crates/*/src` calls, the
#   Rust definitions, Conn's operation lists and release 2214's fixture, the TypeScript allowlist
#   and the shared fixtures;
# - tools/ci-plan/gate_names.py: every test name and anchor the gate scripts expect, in GATE_TEST_FILES.
# monorepo/test_check.py traces what the three open and checks each file is one of these inputs.
CALLERS_DATA = "contracts/hub-inventory/callers.json"
CALLER_ROOTS = ("conn/crates", "conn/apps/server", "conn/apps/gpui/crates", "conn/apps/gpui/panels",
                "conn/apps/ios", "conn/tools", "apps/macos/Sources", "crates/agent/src")
INVENTORY_INPUTS = (
    "docs/openapi.json", "crates/*/src/**", "contracts/hub-shared-operations/src/**",
    "contracts/hub-operations/src/**", "contracts/*.json", "contracts/hub-shared-operations/tests/*.json", "contracts/typescript/export.mjs",
    "conn/apps/server/crates/conn-hub-api/operations.txt",
    "conn/apps/server/crates/conn-hub-api/tests/release-2214.txt",
    "contracts/check-hub-*.sh", *HUB_INVENTORY_TOOLS,
)
# The files the caller scan opens below its roots (callers.py SUFFIXES and SKIP_DIRS; monorepo/test_check.py
# keeps them equal): code and scripts, extensionless scripts, and panel manifests, never prose or assets.
CALLER_SUFFIXES = {".rs", ".swift", ".ts", ".tsx", ".mjs", ".js", ".sh", ".py", ".json", ""}
CALLER_SKIP_DIRS = {"node_modules", "target", "dist", ".git", "Generated", "build", ".build"}
_CALLER_ROOTS: dict[Path, tuple[str, ...]] = {}
# The crates whose tests the gate scripts run by name: tools/ci-plan/gate_names.py resolves each name
# in a `.rs` file below one of their src/ or tests/ folders, so a new or edited file there can define a
# name twice and its check runs.
GATE_CRATES = ("crates/hub", "crates/hub-core", "contracts/hub-shared-operations",
               "conn/crates/conn-orbit", "conn/apps/server/crates/conn-hub-api")
# The files that define the tests and source anchors contracts/check-hub-api.sh and
# check-hub-negative.sh run by name: `tools/ci-plan/gate_names.py files` for this tree, which its
# check compares with this list. Committed, so a change that renames or removes a name in one of them
# selects that check by its path alone.
GATE_TEST_FILES = (
    "conn/apps/ios/scripts/thread-inventory-hub.test.mjs",
    "conn/apps/server/crates/conn-hub-api/src/held_session.rs",
    "conn/apps/server/crates/conn-hub-api/tests/contract.rs",
    "conn/apps/server/crates/conn-hub-api/tests/held_session.rs",
    "conn/apps/server/crates/conn-hub-api/tests/pin.rs",
    "conn/crates/conn-orbit/src/fleet.rs",
    "conn/crates/conn-orbit/src/hub.rs",
    "conn/crates/conn-orbit/src/held_session/tests.rs",
    "conn/crates/conn-orbit/src/profile.rs",
    "conn/crates/conn-orbit/src/realtime.rs",
    "contracts/hub-shared-operations/src/wire.rs",
    "contracts/hub-shared-operations/tests/session_contract.rs",
    "contracts/hub-shared-operations/tests/write_extension_contract.rs",
    "crates/hub-core/src/api/operations.rs",
    "crates/hub-core/src/realtime/replay.rs",
    "crates/hub/src/api/conn_client_tests.rs",
    "crates/hub/src/api/conn_profiles_tests.rs",
    "crates/hub/src/api/hub.rs",
    "crates/hub/src/api/realtime.rs",
    "crates/hub/src/api/tests/route_inventory_tests.rs",
    "crates/hub/src/api/wake_and_me_tests.rs",
)
# conn-orbit's production readers that the API job's negative proofs (contracts/check-hub-negative.sh
# j, k, n and o) build and run in copies, and the tests they run: the conn-me and profile client
# (profile.rs, j), the fleet client and its wake (fleet.rs, k), the held-session machine with no legacy
# fallback and its tests (held_session.rs and held_session/, n and o), the realtime grant read the
# proofs also run (realtime.rs) and the transport all of them read through (hub.rs). A change to
# one, even one that only adds a fallback and renames nothing, runs those proofs (the API job), not
# only the name check. The rest of conn-orbit selects its own checks alone. monorepo/test_check.py
# checks this list against the script's tests and conn-orbit's real module files.
NEGATIVE_PROOF_READERS = tuple(f"conn/crates/conn-orbit/src/{name}" for name in (
    "fleet.rs", "held_session.rs", "held_session/", "hub.rs", "profile.rs", "realtime.rs"))


def negative_proof_reader(path: str) -> bool:
    return any(path == reader or (reader.endswith("/") and path.startswith(reader))
               for reader in NEGATIVE_PROOF_READERS)



def caller_roots(root: Path) -> tuple[str, ...]:
    """The folders the caller scan reads: its callers.json's, else the last known list."""
    key = Path(root).resolve()
    if key not in _CALLER_ROOTS:
        try:
            roots = json.loads((key / CALLERS_DATA).read_text())["roots"]
            _CALLER_ROOTS[key] = tuple(r for r in roots if isinstance(r, str)) or CALLER_ROOTS
        except (OSError, ValueError, KeyError, TypeError):
            _CALLER_ROOTS[key] = CALLER_ROOTS
    return _CALLER_ROOTS[key]


def hub_inventory_input(path: str, root: Path) -> bool:
    """Whether the static inventory, the caller scan or the gate name check reads `path` (or would,
    for a new file there). Inventory prose is read by none of them."""
    if any(match(path, pattern) for pattern in CONTRACTS_INERT):
        return False
    if path in GATE_TEST_FILES or any(match(path, pattern) for pattern in INVENTORY_INPUTS):
        return True
    if path.endswith(".rs") and any(under(path, f"{crate}/{folder}")
                                    for crate in GATE_CRATES for folder in ("src", "tests")):
        return True
    if any(part in CALLER_SKIP_DIRS for part in PurePosixPath(path).parts):
        return False
    if path.startswith("conn/") and path.endswith(".rs"):
        return True  # a classified non-call's symbol is looked for in every Conn Rust file
    name = PurePosixPath(path)
    scanned = name.suffix in CALLER_SUFFIXES and (name.suffix != ".json" or name.name == "conn-panel.json")
    return scanned and any(under(path, folder) for folder in caller_roots(root))


# Hosted web panel packages: one folder per panel with its own package.json. Orbit serves them;
# none ships inside Conn.app, so each is checked on its own (Bun typecheck, test, build).
PANELS_DIR = "conn/apps/gpui/panels"
# Independent pinned Chromium (CEF) runtime descriptor; drives the Required checks authorization
# marker when the pin changes (separate GitHub release asset, never packed per-app).
CHROMIUM_PIN = "conn/apps/gpui/scripts/chromium-pin.json"
# GPUI packaging and Chromium runtime scripts + their offline regression suites (run on Linux in
# conn-gpui-checks.yml's `scripts` job alongside any GPUI macOS check).
GPUI_SCRIPTS = (
    "conn/apps/gpui/scripts/bundle-app.sh",
    "conn/apps/gpui/scripts/test-bundle-app.sh",
    "conn/apps/gpui/scripts/chromium_runtime.py",
    "conn/apps/gpui/scripts/test_chromium_runtime.py",
    "conn/apps/gpui/scripts/mini_sign_chromium_runtime.py",
    "conn/apps/gpui/scripts/test_mini_sign_chromium_runtime.py",
)
# Conn Desktop's project actions, read at the opened root: Conn's own and the combined repository's.
PROJECT_ACTION_FILES = ("conn.json", "conn/conn.json")
# The agent's launcher for main's release planner: tools/ci-plan/test_planner_reuse.py reads its module list.
PLANNER_LAUNCHER = "crates/agent/src/executor/instance/fleet/runtime.rs"
# The UniFFI bridge whose Swift bindings the iPhone app commits (conn/apps/ios/ConnCore/Generated).
# No Cargo graph reaches the app, so a change that conn-ffi builds from selects the iOS checks.
CONN_FFI = "conn/crates/conn-ffi"
# Conn's server release workflow, at the root .github. It publishes (once approved) and is not a
# check, so it stays out of TRUSTED_PREFIXES and CHECK_JOBS. tools/check.sh compares its toolchain
# pin with the server's and the release tools' tests read it, so it selects the server checks.
SERVER_RELEASE_WORKFLOWS = (".github/workflows/conn-server-release.yml",)
# Conn Server's release tools (gate, archive and manifest checks, signer, verifiers) and their Node
# tests. No Cargo package, Conn build or CI check reads them; only their own suite does, together
# with every workflow file (the runner and job rules in workflows.test.mjs). So they run that suite,
# not the server's Rust checks: tools/check.sh --group rust runs it too when the server checks run.
RELEASE_TOOLS = "conn/apps/server/tools/release/"
# Orbit's macOS app: OrbitCore's IPC tests and the onboarding state (macos-ipc.yml through ci.yml).
MACOS_APP = "apps/macos/"
REMOTE_CONTROL = "apps/remote-control/"
SCREEN_HELPER = REMOTE_CONTROL + "macos"
# The service's LaunchAgent template. Orbit.app reads the switch's path from the installed copy, and its
# RemoteControlTests read the template.
REMOTE_CONTROL_AGENT = REMOTE_CONTROL + "resources/"
# The screen protocol vectors the helper's Swift ProtocolParityTests read beside the Rust tests.
SCREEN_PROTOCOL_VECTORS = "contracts/screen-transport/fixtures/"
REMOTE_CONTROL_INPUTS = (
    "contracts/screen-transport/",
    "crates/proto/", "crates/atomic-file/", "crates/core-yaml/", "contracts/hub-shared-operations/", "contracts/hub-operations/",
)
RUST_BUILD_CONFIG = {".cargo/config", ".cargo/config.toml", "rust-toolchain", "rust-toolchain.toml"}
# The standalone build runs from apps/remote-control. Cargo and rustup also
# read its ancestors' configuration, but the root lockfile belongs to Orbit.
REMOTE_CONTROL_CONFIG = RUST_BUILD_CONFIG | {"apps/" + path for path in RUST_BUILD_CONFIG}
# The static PHP definition, its pins and the build and proof scripts, whose tests also read the
# publishing workflow. Validated in tooling; static-php.yml builds, proves and publishes on main.
STATIC_PHP = ("tools/static-php/", ".github/workflows/static-php.yml")
# The isolated provider package checks. CI runs their offline tests, which read core.yaml's pins, in tooling.
PROVIDER_PROOFS = ("tools/provider-proofs/", "crates/core-yaml/core.yaml")
RELEASE_TOOL_WORKFLOWS = ".github/workflows/"

# The iPhone app's standalone prose: outside every Xcode target (project.yml lists the sources),
# the scripts' inputs and both docs sites. test_surfaces checks that the project files never name
# them. Everything else under conn/apps/ios/ selects the iOS checks.
IOS_DOCS = ("conn/apps/ios/*.md", "conn/apps/ios/docs/*.md", "conn/apps/ios/scripts/thread-qa/README.md")
# The repository skills' Markdown, which agents read and no CI job does. Exact shapes only: a skill's
# scripts and configuration (scripts/*.py, agents/openai.yaml) are not prose.
AGENT_SKILL_DOCS = (".agents/skills/*/SKILL.md", ".agents/skills/*/references/*.md")
# The repository's agent instructions. They select no CI job; monorepo/check.py checks their links as it does the
# exempt prose's. Exact paths only (their CLAUDE.md symlinks are not listed), and not is_prose(): checks may name them.
AGENT_INSTRUCTIONS = ("AGENTS.md", "conn/AGENTS.md", "conn/apps/server/AGENTS.md", "conn/apps/gpui/AGENTS.md")
# Paths that no check reads. Each entry is deliberate; anything unlisted is conservative.
CONN_INERT = (
    "conn/*.md", "conn/LICENSE", "conn/conn.json", "conn/.gitignore",
    "conn/.agents/**", "conn/.claude/**", "conn/apps/*/.claude/**",
    # GitHub reads workflows only from the root .github; conn/.github (templates) is inert.
    "conn/.github/**",
    # Run by hand on agent machines; it has no check of its own.
    "conn/tools/orbit-task-check.sh",
    # The design labs have no CI jobs (conn/AGENTS.md).
    "conn/tools/design-labs/**",
    "conn/apps/server/docs/**", "conn/apps/gpui/docs/**",
    "conn/apps/server/*.md", "conn/apps/gpui/*.md",
    "conn/apps/gpui/references.pin", "conn/apps/gpui/icons/**",
    *IOS_DOCS,
)
# Top-level entries outside conn/ that Orbit's planner already understands (or ignores on
# purpose, as before the import). A new top-level entry is unknown and runs everything.
ORBIT_KNOWN = (
    "apps/**", "crates/**", "dev/**", "docs/**", "node/**", "proofs/**", "scripts/**", "swamp/**", "tools/**", "monorepo/*.py",
    ".agents/**", ".claude/**", ".config/**", ".github/**", "contracts/**",
    "AGENTS.md", "CLAUDE.md", "README.md", "LICENSE", ".gitignore", "conn.json",
    "Cargo.toml", "Cargo.lock", "clippy.toml", *RUST_BUILD_CONFIG, *TRUSTED_PROSE,
)

# What proofs/offline/ reads. The live proofs themselves need Incus and never run in CI jobs.
PROOFS_OFFLINE = ("proofs/", ".github/workflows/proofs-spike.yml", "crates/hub/Cargo.toml", "crates/agent/Cargo.toml",
                  # The templates and pins its fixtures must agree with.
                  "crates/agent/assets/instances/", "crates/agent-database/src/server.rs", "crates/proto/src/nats.rs",
                  "crates/ext-metrics/src/workload.rs", "crates/ext-metrics/src/exporters.rs")


def proofs_offline_input(path: str) -> bool:
    return any(path == p or (p.endswith("/") and path.startswith(p)) for p in PROOFS_OFFLINE)


# Root CI jobs that check (not release). plan.py emits a subset; gate.py requires exactly it.
def is_prose(path: str) -> bool:
    """The exempt standalone prose: TRUSTED_PROSE, IOS_DOCS and AGENT_SKILL_DOCS, which no CI job reads."""
    return path in TRUSTED_PROSE or any(match(path, pattern) for pattern in IOS_DOCS + AGENT_SKILL_DOCS)


CHECK_JOBS = ("lint", "rust", "rust-clippy", "nats", "macos-agent", "macos-ipc", "remote-control", "screen-helpers", "docs",
              "tooling", "conn-gpui", "conn-server-checks", "conn-server-ci", "conn-checks", "conn-ios")


def match(path: str, pattern: str) -> bool:
    """`dir/**` matches everything below `dir`; `*` never crosses a folder."""
    parts = path.split("/")
    if pattern.endswith("/**"):
        prefix = pattern[:-3].split("/")
        return len(parts) > len(prefix) and all(
            fnmatch.fnmatchcase(part, glob) for part, glob in zip(parts, prefix))
    globs = pattern.split("/")
    return len(parts) == len(globs) and all(
        fnmatch.fnmatchcase(part, glob) for part, glob in zip(parts, globs))


def conn_chart(path: str) -> bool:
    return path.startswith("conn/docs/flows/") and path.endswith(".mmd")


# The Conn site's adapter, its chart data and its generated copy of the shared renderer: the Orbit
# docs job checks the copy against a fresh build and runs the adapter on the shared bundle.
CONN_RENDERER_FILES = ("conn/docs/flow.js", "conn/docs/sequence-diagram.js", "conn/docs/flow.css")
CONN_CHART_DATA = "conn/docs/flows-data/"


def conn_renderer_input(path: str) -> bool:
    return conn_chart(path) or path.startswith(CONN_CHART_DATA) or path in CONN_RENDERER_FILES


def remote_control_input(path: str) -> bool:
    if path.startswith(REMOTE_CONTROL) or path in REMOTE_CONTROL_CONFIG or path == "Cargo.toml":
        return True
    return path.startswith(REMOTE_CONTROL_INPUTS) and not any(match(path, pattern) for pattern in CONTRACTS_INERT)


def under(path: str, folder: str) -> bool:
    return folder in (".", "") or path == folder or path.startswith(folder + "/")


# ---------------------------------------------------------------- compile-time includes

# `include_str!`/`include_bytes!` of a literal path, relative to the source file or to
# CARGO_MANIFEST_DIR (the same forms plan.py reads for Orbit).
INCLUDE = re.compile(
    r'\binclude_(?:str|bytes)!\s*\(\s*'
    r'(?:(concat!\s*\(\s*env!\("CARGO_MANIFEST_DIR"\)\s*,\s*))?"([^"\\]+)"'
)
# Files a test reads at run time from a path fixed at compile time, relative to CARGO_MANIFEST_DIR:
# `concat!(env!("CARGO_MANIFEST_DIR"), "/../x")`, `Path::new(env!("CARGO_MANIFEST_DIR")).join("../x")`
# and `format!("{ROOT}/../x")` after `const ROOT: &str = env!("CARGO_MANIFEST_DIR")`. A path with a
# placeholder in it is not literal and is not followed.
MANIFEST_READS = (
    re.compile(r'concat!\s*\(\s*env!\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*,\s*"([^"\\{}]+)"\s*,?\s*\)'),
    re.compile(r'env!\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*\)?\s*\.join\(\s*"([^"\\{}]+)"\s*\)'),
)
ROOT_CONST = re.compile(r'\bconst\s+ROOT\s*:\s*&str\s*=\s*env!\(\s*"CARGO_MANIFEST_DIR"\s*\)')
ROOT_READ = re.compile(r'"\{ROOT\}(/[^"\\{}]+)"')
SKIP_DIRS = {"target", "node_modules", ".refs", ".git", "dist"}
_INCLUDES: dict[Path, dict[str, set[str]]] = {}
_TEST_READS: dict[Path, dict[str, set[str]]] = {}
_ORBIT_INCLUDES: dict[Path, dict[str, set[str]]] = {}


def test_path(path: str) -> bool:
    """A test, fixture or example file by its path (Cargo's test targets and Orbit's test modules)."""
    parts = PurePosixPath(path).parts
    return any(
        p in {"tests", "testdata", "fixtures", "benches", "examples"}
        or p.endswith(("_tests", "_tests.rs", "_fixtures"))
        or p == "tests.rs"
        for p in parts
    )


TEST_MODULE = re.compile(r"#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{")
LEXEME = re.compile(r'//[^\n]*|/\*.*?\*/|r(#*)".*?"\1|b?"(?:\\.|[^"\\])*"|'
                    r"b?'(?:\\.|[^'\\])'|[{}]", re.S)


def inline_test_spans(text):
    """`(start, end)` offsets of each inline `#[cfg(test)] mod name { ... }` body.

    Braces inside comments, strings and char literals do not count. A module whose braces do
    not balance yields no span, so its includes stay release inputs (conservative)."""
    spans = []
    for module in TEST_MODULE.finditer(text):
        depth = 1
        for lexeme in LEXEME.finditer(text, module.end()):
            token = lexeme[0]
            if token == "{":
                depth += 1
            elif token == "}":
                depth -= 1
                if depth == 0:
                    spans.append((module.end(), lexeme.start()))
                    break
    return spans


def _index(root: Path) -> None:
    key = Path(root).resolve()
    if key in _INCLUDES:
        return
    index: dict[str, set[str]] = defaultdict(set)
    reads: dict[str, set[str]] = defaultdict(set)  # target -> sources that read it from tests
    built: dict[str, set[str]] = defaultdict(set)  # target -> sources whose build includes it
    for folder, dirs, files in (walk for top in ("conn", CONTRACTS.dir) for walk in os.walk(key / top)):
        dirs[:] = [d for d in dirs if d not in SKIP_DIRS]
        for file in files:
            if not file.endswith(".rs"):
                continue
            source = Path(folder) / file
            relative = source.relative_to(key).as_posix()
            try:
                text = source.read_text()
            except (OSError, UnicodeDecodeError):
                continue
            manifest = None

            def base():
                nonlocal manifest
                if manifest is None:
                    found = next((parent for parent in source.parents if (parent / "Cargo.toml").exists()), None)
                    manifest = found.relative_to(key).as_posix() if found is not None else ""
                return manifest or None

            found: list[tuple[int, str]] = []
            for match in INCLUDE.finditer(text):
                if match[1]:
                    if base() is None:
                        continue
                    found.append((match.start(), posixpath.normpath(posixpath.join(base(), match[2].lstrip("/")))))
                else:
                    found.append((match.start(), posixpath.normpath(posixpath.join(posixpath.dirname(relative),
                                                                                    match[2]))))
            runtime = [m for pattern in MANIFEST_READS for m in pattern.finditer(text)]
            if ROOT_CONST.search(text):
                runtime += list(ROOT_READ.finditer(text))
            for match in runtime:
                if base() is not None:
                    found.append((match.start(), posixpath.normpath(posixpath.join(base(), match[1].lstrip("/")))))
            if not found:
                continue
            spans = None
            for start, target in found:
                index[target].add(relative)
                if test_path(relative):
                    reads[target].add(relative)
                    continue
                if spans is None:
                    spans = inline_test_spans(text)
                (reads if any(a <= start < b for a, b in spans) else built)[target].add(relative)
    _INCLUDES[key] = dict(index)
    # A source that also includes the file outside its tests is a build input, not a test reader.
    _TEST_READS[key] = {target: sources - built.get(target, set()) for target, sources in reads.items()}


def included_by(root: Path) -> dict[str, set[str]]:
    """Every path a Conn or contracts Rust source reads at a path fixed at compile time -> the reading files.

    `include_str!`/`include_bytes!`, and a test's read relative to CARGO_MANIFEST_DIR (MANIFEST_READS).
    A file such as a panel's conn-panel.json can be a panel's own file and a Rust crate's input
    at once; its crate must build and test when it changes, is renamed or is deleted (the include
    still names the old path). The contract crates include Orbit's docs/openapi.json and the
    shared fixtures (the exporter's tests prove the checked-in document is its output), and Conn's
    clients read the same fixtures in their tests (conn-orbit, Desktop's conn-app)."""
    _index(root)
    return _INCLUDES[Path(root).resolve()]


def test_readers(root: Path) -> dict[str, set[str]]:
    """Of included_by, the sources that read each path only in tests (a test file or an inline
    `#[cfg(test)]` module): their own package's check, not their dependents'."""
    _index(root)
    return _TEST_READS[Path(root).resolve()]


def orbit_included_by(root: Path) -> dict[str, set[str]]:
    """Every path an Orbit Rust source under `crates/` includes via `include_str!`/`include_bytes!` ->
    the including files. Lets `select()` pass embedded `conn/` inputs (such as `ios_release.py`
    and `mini_sign_chromium_runtime.py`) to `plan.py`."""
    key = Path(root).resolve()
    cached = _ORBIT_INCLUDES.get(key)
    if cached is not None:
        return cached
    index: dict[str, set[str]] = defaultdict(set)
    crates_dir = key / "crates"
    if crates_dir.is_dir():
        for folder, dirs, files in os.walk(crates_dir):
            dirs[:] = [d for d in dirs if d not in SKIP_DIRS]
            for file in files:
                if not file.endswith(".rs"):
                    continue
                source = Path(folder) / file
                relative = source.relative_to(key).as_posix()
                try:
                    text = source.read_text()
                except (OSError, UnicodeDecodeError):
                    continue
                manifest = None

                def base():
                    nonlocal manifest
                    if manifest is None:
                        found = next((parent for parent in source.parents if (parent / "Cargo.toml").exists()), None)
                        manifest = found.relative_to(key).as_posix() if found is not None else ""
                    return manifest or None

                for m in INCLUDE.finditer(text):
                    if m[1]:
                        if base() is None:
                            continue
                        target = posixpath.normpath(posixpath.join(base(), m[2].lstrip("/")))
                    else:
                        target = posixpath.normpath(posixpath.join(posixpath.dirname(relative), m[2]))
                    index[target].add(relative)
    result = dict(index)
    _ORBIT_INCLUDES[key] = result
    return result


# ---------------------------------------------------------------- Cargo graphs


class Graphs:
    """The union of Conn's resolved Cargo graphs, keyed by package folder."""

    def __init__(self, documents: dict[str, dict], root: Path):
        self.members: dict[str, dict[str, str]] = {}  # workspace -> {folder: name}
        self.packages: dict[str, set[str]] = defaultdict(set)  # workspace -> path package folders
        self.normal: dict[str, set[str]] = defaultdict(set)  # folder -> dependent folders
        self.dev: dict[str, set[str]] = defaultdict(set)
        for key, data in documents.items():
            packages = {p["id"]: p for p in data["packages"]}

            def folder(pk):
                path = Path(packages[pk]["manifest_path"]).resolve().parent
                return os.path.relpath(path, root).replace(os.sep, "/")

            members = set(data["workspace_members"])
            self.members[key] = {folder(pk): packages[pk]["name"] for pk in members}
            for pk, package in packages.items():
                if package.get("source") is None:
                    self.packages[key].add(folder(pk))
            for node in data["resolve"]["nodes"]:
                if packages[node["id"]].get("source") is not None:
                    continue
                dependent = folder(node["id"])
                for dep in node["deps"]:
                    target = packages[dep["pkg"]]
                    kinds = {kind["kind"] for kind in dep["dep_kinds"]}
                    if target.get("source") is not None:
                        continue
                    if kinds & {None, "build"}:
                        self.normal[folder(dep["pkg"])].add(dependent)
                    if "dev" in kinds:
                        self.dev[folder(dep["pkg"])].add(dependent)

    def package_of(self, key: str, path: str) -> str | None:
        best = None
        for folder in self.packages[key]:
            if under(path, folder) and (best is None or len(folder) > len(best)):
                best = folder
        return best

    def built(self, seeds: set[str]) -> set[str]:
        """Seeds and their normal and build dependents, transitively: what a build of them changes."""
        seen, queue = set(seeds), deque(seeds)
        while queue:
            for dependent in self.normal.get(queue.popleft(), ()):
                if dependent not in seen:
                    seen.add(dependent)
                    queue.append(dependent)
        return seen

    def affected(self, seeds: set[str]) -> set[str]:
        """Seeds, their normal and build dependents transitively, then one dev hop."""
        seen = self.built(seeds)
        return seen | {d for folder in seen for d in self.dev.get(folder, ())}


def cargo_metadata(root: Path, folder: str) -> dict:
    return json.loads(subprocess.run(
        ["cargo", "metadata", "--locked", "--format-version", "1"],
        cwd=root / folder, check=True, capture_output=True, text=True,
    ).stdout)


def load_all_metadata(root: Path) -> dict[str, dict]:
    # Run the first workspace synchronously so `RUSTUP_AUTO_INSTALL=1` never races installing the
    # shared Conn toolchain, then resolve the remaining workspaces concurrently.
    first, rest = CONN_WORKSPACES[0], CONN_WORKSPACES[1:]
    result = {first.key: cargo_metadata(root, first.dir)}
    if rest:
        with ThreadPoolExecutor(max_workers=len(rest)) as pool:
            futures = {ws.key: pool.submit(cargo_metadata, root, ws.dir) for ws in rest}
            for key, fut in futures.items():
                result[key] = fut.result()
    return result


def load_graphs(root: Path) -> Graphs:
    return Graphs(load_all_metadata(root), root)


# ---------------------------------------------------------------- selection


@dataclass
class Selection:
    orbit_paths: set[str] = field(default_factory=set)  # handed to plan.py
    core: set[str] = field(default_factory=set)  # conn/ workspace members; "" = whole workspace
    gpui: bool = False  # Desktop workspace on macOS (whole workspace)
    gpui_scripts: bool = False  # GPUI packaging & Chromium Python suites (offline on Linux)
    server: bool = False  # tools/check.sh groups lint, test and flows
    server_packages: set[str] = field(default_factory=set)  # conn/apps/server members; "" = whole workspace
    server_release: bool = False  # the production musl build
    hub_api: bool = False  # contracts/check-hub-api.sh: served document to generated client
    contracts: bool = False  # contracts/ workspace fmt/clippy/test and the Cargo boundary check
    typescript: bool = False  # contracts/typescript/check.sh, in the panels lane (Node and Bun)
    decode_check: bool = False  # standalone; the server checks already run it
    panels: set[str] = field(default_factory=set)  # folders under conn/
    panel_starter: bool = False
    overlay: bool = False  # the annotation overlay browser tests (node + Chrome)
    conn_docs: bool = False
    ios: bool = False  # bindings on Linux, core and DesignKit-free Swift on hosted/self-hosted macOS
    ios_rust: bool = False  # rebuild conn-ffi Rust bindings & XCFramework (false for Swift-only edits)
    tooling: bool = False  # ci-plan and monorepo tests, verify-import, actionlint
    # The static Hub inventory, caller scan and gate test names (Python, no build), in tooling.
    hub_inventory: bool = False
    release_tools: bool = False  # Conn Server's release-tool Node suite (in tooling unless the server checks run)
    macos_ipc: bool = False  # Orbit's macOS app: OrbitCore IPC tests and the onboarding state
    remote_control: bool = False
    screen_helper: bool = False
    static_php: bool = False  # static PHP definition, pins and script tests (in tooling)
    provider_proofs: bool = False  # offline tests of the isolated provider package checks (in tooling)
    proofs_offline: bool = False  # the live proof engine's offline tests (Bun, no Incus), in tooling
    full: list[str] = field(default_factory=list)  # why every check runs
    clean: bool = False  # run without restored caches
    unknown: list[str] = field(default_factory=list)
    direct: set[str] = field(default_factory=set)  # Conn package folders that own or read a changed path
    affected: set[str] = field(default_factory=set)  # with their consumers: whose tests the change can break

    def conn_jobs(self) -> dict:
        core = "--workspace" if "" in self.core else " ".join(sorted(self.core))
        server_pkgs = (
            "--workspace"
            if "" in self.server_packages or (self.server and not self.server_packages)
            else " ".join(sorted(self.server_packages))
        )
        return {
            "conn_core": bool(self.core),
            "conn_core_packages": core,
            "conn_mac_macos": self.gpui,
            "conn_mac_scripts": self.gpui_scripts or self.gpui,
            "conn_server": self.server,
            "conn_server_packages": server_pkgs,
            "conn_server_release": self.server_release,
            "conn_hub_api": self.hub_api,
            "conn_contracts": self.contracts,
            "conn_typescript": self.typescript,
            "conn_decode_check": self.decode_check,
            "conn_panels": json.dumps(sorted(self.panels), separators=(",", ":")),
            "conn_panel_starter": self.panel_starter,
            "conn_overlay": self.overlay,
            "conn_docs": self.conn_docs,
            "conn_ios": self.ios,
            "conn_ios_rust": self.ios_rust,
            "conn_release_tools": self.release_tools and not self.server,
            "static_php": self.static_php,
            "provider_proofs": self.provider_proofs,
            "proofs_offline": self.proofs_offline,
            "hub_inventory": self.hub_inventory,
            # The tooling job's own checks (actionlint, the ci-plan and monorepo tests, verify-import),
            # which run whenever the job did before the inventory step joined it.
            "tooling_checks": self.tooling_checks(),
        }

    def tooling_checks(self) -> bool:
        return self.tooling or self.static_php or self.proofs_offline or (self.release_tools and not self.server)

    def jobs(self) -> set[str]:
        jobs = set()
        if self.tooling_checks() or self.hub_inventory or self.provider_proofs:
            jobs.add("tooling")
        if self.macos_ipc:
            jobs.add("macos-ipc")
        if self.remote_control:
            jobs.add("remote-control")
        if self.screen_helper:
            jobs.add("screen-helpers")
        if self.core or self.gpui or self.gpui_scripts:
            jobs.add("conn-gpui")
        if self.server:
            jobs.add("conn-server-checks")
        if self.server_release:
            jobs.add("conn-server-ci")
        if (self.hub_api or self.contracts or self.typescript or self.decode_check or self.panels
                or self.panel_starter or self.overlay or self.conn_docs):
            jobs.add("conn-checks")
        if self.ios:
            jobs.add("conn-ios")
        return jobs


def panel_folders(root: Path) -> list[str]:
    """Every hosted panel package (a folder under PANELS_DIR with a package.json), relative to conn/."""
    return sorted(manifest.parent.relative_to(root / "conn").as_posix()
                  for manifest in (root / PANELS_DIR).glob("*/package.json"))


def everything(root: Path, reason: str, *, clean: bool = False) -> Selection:
    """Every check: the reference that a selection is compared with."""
    return Selection(
        orbit_paths=set(), core={""}, gpui=True, gpui_scripts=True, server=True, server_packages={""},
        server_release=True, hub_api=True, contracts=True, typescript=True, decode_check=False,
        panels=set(panel_folders(root)), panel_starter=True, overlay=True, conn_docs=True,
        ios=True, ios_rust=True, tooling=True, macos_ipc=True, remote_control=True, static_php=True, hub_inventory=True,
        provider_proofs=True, proofs_offline=True,
        screen_helper=True, full=[reason], clean=clean,
    )


def select(paths: set[str], root: Path, graphs=None) -> Selection:
    """`graphs` is a Graphs or a callable returning one; it is read only when a Rust path needs it."""
    paths = {p for p in paths if p}
    if len(paths) > LARGE_DIFF:
        # An import: whatever the paths are, CI definitions among them or not, it runs cold.
        result = everything(root, f"{len(paths)} changed paths (over {LARGE_DIFF})", clean=True)
        orbit_inc = orbit_included_by(root)
        result.orbit_paths = {p for p in paths if not under(p, "conn") or p in orbit_inc}
        return result
    loaded = graphs if isinstance(graphs, Graphs) else None

    def graph():
        nonlocal loaded
        if loaded is None:
            loaded = graphs() if callable(graphs) else load_graphs(root)
        return loaded

    result = Selection()
    seeds: set[str] = set()  # package folders
    own: set[str] = set()  # package folders whose own tests read a changed file: their check, not their dependents'
    whole: set[str] = set()  # workspace keys
    surfaced: list[str] = []  # paths that matched a rule which must select a check

    for path in sorted(paths):
        if hub_inventory_input(path, root):
            # Read by the static inventory, the caller scan or the gate name check: those run too,
            # whatever else the path selects (no other rule sees a renamed test or a new call).
            result.hub_inventory = True
        if path in SCOPED_WORKFLOWS:
            scope = SCOPED_WORKFLOWS[path]
            result.tooling = True
            if scope != "tooling-only":
                result.clean = True
            if scope == "conn-server-checks":
                result.server = True
                result.server_packages.add("")
            elif scope == "conn-server-ci":
                result.server_release = True
            elif scope == "conn-gpui":
                result.core.add("")
                result.gpui = True
                result.gpui_scripts = True
            elif scope == "conn-checks":
                result.hub_api = result.contracts = result.typescript = result.decode_check = True
                result.panel_starter = result.overlay = result.conn_docs = True
                result.panels.update(panel_folders(root))
            elif scope == "conn-ios":
                result.ios = True
                result.ios_rust = True
            elif scope == "macos-ipc":
                result.macos_ipc = True
        elif path.startswith(TRUSTED_TEST_PREFIXES) and path.endswith(".py"):
            # Test-only edits in tools/ci-plan/ or monorepo/ verify in tooling + always-on lint
            # without forcing a 31-job cold run. github.py still blocks proof reuse for them.
            result.tooling = True
            continue
        elif path not in TRUSTED_PROSE and any(
                path == p or (p.endswith("/") and path.startswith(p)) for p in FULL_TRUSTED_PREFIXES):
            result.full.append(f"CI definition or selector changed: {path}")
            result.clean = True
        if path.startswith(".github/"):
            result.tooling = True  # actionlint reads every workflow and its config
        if path.startswith(RELEASE_TOOL_WORKFLOWS):
            result.release_tools = True  # workflows.test.mjs reads every workflow
        if path.startswith((MACOS_APP, REMOTE_CONTROL_AGENT)) or path == ".github/workflows/macos-ipc.yml":
            result.macos_ipc = True
        if path.startswith(STATIC_PHP):
            result.static_php = True
        if path.startswith(PROVIDER_PROOFS):
            result.provider_proofs = True
        if proofs_offline_input(path):
            result.proofs_offline = True
        if path in PROJECT_ACTION_FILES:
            result.tooling = True  # monorepo/test_check.py keeps the two files equivalent
        if path == PLANNER_LAUNCHER:
            result.tooling = True  # test_planner_reuse.py starts the planner as this file does
        if path in SERVER_RELEASE_WORKFLOWS:
            # tools/check.sh compares its toolchain pin; the release itself is not CI's.
            result.server = True
            result.server_packages.add("")
            if not under(path, "conn"):
                result.orbit_paths.add(path)
                continue
        if PurePosixPath(path).name in ("Cargo.toml", "Cargo.lock"):
            # A manifest or lockfile can add a path edge between the products or a retired
            # source: contracts/check_boundaries.py reads every workspace's graph.
            result.contracts = True
        if not under(path, "conn"):
            result.orbit_paths.add(path)
            inert = any(match(path, pattern) for pattern in CONTRACTS_INERT)
            if remote_control_input(path):
                result.remote_control = True
            if under(path, SCREEN_HELPER) or path.startswith(SCREEN_PROTOCOL_VECTORS):
                result.screen_helper = True
            api_input = not inert and (
                any(path == s or (s.endswith("/") and path.startswith(s)) for s in SCHEMAS)
                or any(match(path, pattern) for pattern in HUB_API_INPUTS))
            if path == CATALOGUE_EXPORT:
                # The router's catalogue export: the API job joins what it writes.
                api_input = True
                surfaced.append(path)
            if api_input:
                result.hub_api = True
                if path == HUB_API_DOCUMENT:
                    # A document-only edit checks conn-hub-api's own generation & contract tests
                    # without fanning out to GPUI/iOS/Server unless generated src/ also changes.
                    own.add(HUB_API)
                    surfaced.append(path)
            if path.startswith(DOCUMENT_SOURCES) and not inert:
                result.contracts = result.hub_api = result.typescript = True
                surfaced.append(path)
            if path in TYPESCRIPT_INPUTS or path.startswith(TYPESCRIPT):
                # No Cargo package: its own check only, never the contracts workspace's.
                result.typescript = True
                surfaced.append(path)
            # A contract crate that includes this path (docs/openapi.json, a fixture): the contracts
            # job tests it. Only a library include changes what the crate's users build.
            for source in sorted(s for s in included_by(root).get(path, ()) if under(s, CONTRACTS.dir)):
                result.contracts = True
                surfaced.append(path)
                if not NON_LIBRARY_TARGETS & set(PurePosixPath(source).parts[2:]):
                    package = next((found for key in graph().packages
                                    if (found := graph().package_of(key, source)) is not None), None)
                    if package is not None:
                        seeds.add(package)
            # A Conn crate that reads this file (a shared fixture, the document): conn-orbit's and
            # Desktop's tests read contracts/*.json across the workspace boundary. A read from tests
            # runs that package's own check; a build input seeds it, so its dependents follow.
            tests_only = test_readers(root).get(path, set())
            for source in sorted(s for s in included_by(root).get(path, ()) if under(s, "conn")):
                ws = next((w for w in CONN_WORKSPACES if under(source, w.dir)), None)
                package = graph().package_of(ws.key, source) if ws is not None else None
                if package is None:
                    result.full.append(f"read by {source}, outside every Conn package: {path}")
                    continue
                (own if source in tests_only else seeds).add(package)
                surfaced.append(path)
            if not api_input and under(path, CONTRACTS.dir) and not path.startswith(TYPESCRIPT) \
                    and not inert:
                # The contracts workspace, its crates and the boundary check. A contract crate
                # is a path package in the workspaces that use it, so its dependents follow. Its
                # own tests, benches and examples build in the contracts workspace alone (a path
                # dependency compiles only the library), so they seed no user; a Conn crate that
                # reads one of their fixtures is selected above, through included_by.
                result.contracts = True
                package = next((found for key in graph().packages
                                if (found := graph().package_of(key, path)) is not None), None)
                if package is not None:
                    if PurePosixPath(path).relative_to(package).parts[0] not in NON_LIBRARY_TARGETS:
                        seeds.add(package)
                    surfaced.append(path)
            if not any(match(path, pattern) for pattern in ORBIT_KNOWN):
                result.full.append(f"unknown top-level path: {path}")
                result.unknown.append(path)
            continue

        # ------------------------------------------------ conn/
        hit = False
        # An Orbit crate under crates/ that includes this conn/ path at compile time (e.g.
        # embedded signing/release scripts in orbit-agent) must see it in plan.py too.
        if path in orbit_included_by(root):
            result.orbit_paths.add(path)
        # A Rust crate that reads this path at compile time builds and tests again, whatever
        # other rule (a panel's, an inert one) the path also matches. Reads from tests only run
        # that package's own check without fanning out to dependents.
        tests_only = test_readers(root).get(path, set())
        for source in sorted(included_by(root).get(path, ())):
            ws = next((w for w in CONN_WORKSPACES if under(source, w.dir)), None)
            package = graph().package_of(ws.key, source) if ws is not None else None
            if package is None:
                result.full.append(f"included by {source}, outside every Conn package: {path}")
                continue
            (own if source in tests_only else seeds).add(package)
            surfaced.append(path)
        if path in CONN_ALL:
            whole.update(ws.key for ws in CONN_WORKSPACES)
            result.panels.update(panel_folders(root))
            result.panel_starter = result.overlay = result.conn_docs = True
            result.ios = result.ios_rust = result.server = True
            result.server_packages.add("")
            hit = True
        if path in CONN_WIDE:
            whole.update(ws.key for ws in CONN_WORKSPACES)
            hit = True
        if path.startswith(SERVER_WIDE_PREFIXES):
            whole.update({"conn-server", "conn-hub-api", "conn-decode-check"})
            hit = True
        if path.startswith("conn/apps/server/helpers/sdk-host/"):
            result.server = result.server_release = True
            result.server_packages.add("")
            hit = True
        if path.startswith("conn/apps/server/fixtures/sessions/"):
            result.decode_check = True
            hit = True
        if path.startswith(HUB_API + "/"):
            result.hub_api = True
        if negative_proof_reader(path):
            # conn-orbit's readers that the negative proofs build and run: their own check runs too.
            result.hub_api = True
            surfaced.append(path)
        if path in SERVER_RELEASE_WORKFLOWS:
            hit = True
        if path.startswith(RELEASE_TOOLS):
            # Their suite only: never the server workspace, its dependents or its builds.
            result.release_tools = True
            hit = True
        if path.startswith(PANELS_DIR + "/"):
            # A file of a hosted panel package checks that package; one outside every package
            # (a panel without package.json, such as nodes-relay) has no Bun check of its own.
            parts = PurePosixPath(path.removeprefix("conn/")).parts
            if len(parts) > 4 and (root / "conn" / Path(*parts[:4]) / "package.json").exists():
                result.panels.add("/".join(parts[:4]))
            hit = True
        if path in GPUI_SCRIPTS:
            result.gpui_scripts = True
            surfaced.append(path)
            hit = True
        if path == CHROMIUM_PIN:
            result.gpui_scripts = True
            result.tooling = True
            surfaced.append(path)
            hit = True
        if path.startswith("conn/tools/panel-starter/"):
            result.panel_starter = True
            hit = True
        if path.startswith("conn/apps/gpui/crates/conn-panel-browser/"):
            result.overlay = True
        if path.startswith("conn/apps/ios/") and not is_prose(path):
            result.ios = True
            swift_or_script_only = (
                (path.startswith(IOS_SWIFT_ONLY_PREFIXES) and path.endswith(".swift"))
                or path in IOS_SCRIPT_ONLY_FILES
                or path.startswith("conn/apps/ios/scripts/thread-qa/")
                or (path.startswith("conn/apps/ios/scripts/test_") and path.endswith(".py"))
            )
            if not swift_or_script_only:
                result.ios_rust = True
            surfaced.append(path)
            hit = True
        if path.startswith("conn/docs/"):
            result.conn_docs = True
            if conn_renderer_input(path):
                result.orbit_paths.add(path)  # shared renderer corpus and Conn site copy in the docs job
            hit = True
        if any(match(path, pattern) for pattern in CONN_INERT):
            hit = True

        ws = next((w for w in CONN_WORKSPACES if under(path, w.dir)), None)
        if ws is not None and not hit:
            rel = path.removeprefix(ws.dir + "/") if ws.dir != path else ""
            if rel in WORKSPACE_FILES or rel.startswith(".cargo/"):
                whole.add(ws.key)
            elif ws.key == "conn-core" and graph().package_of(ws.key, path) is None \
                    and not path.startswith("conn/crates/"):
                ws = None  # beside the core's crates (a new app or folder): unknown
            else:
                package = graph().package_of(ws.key, path)
                if package is not None:
                    seeds.add(package)
                    surfaced.append(path)
                else:
                    # Not in a package now: a deleted or moved crate, or an unlisted input.
                    whole.add(ws.key)
                    result.unknown.append(path)
            hit = ws is not None
        if not hit:
            result.full.append(f"unknown Conn path: {path}")
            result.unknown.append(path)

    if result.full:
        reference = everything(root, result.full[0])
        reference.full, reference.clean = result.full, result.clean
        reference.orbit_paths, reference.unknown = result.orbit_paths, result.unknown
        return reference

    result.direct = seeds | own
    result.affected = seeds | own
    if own:
        g = graph()
        core = g.members["conn-core"]
        srv = g.members["conn-server"]
        result.core |= {core[f] for f in own if f in core}
        result.gpui |= bool(own & set(g.members["conn-desktop"]))
        srv_own = {srv[f] for f in own if f in srv}
        if srv_own:
            result.server = True
            result.server_packages |= srv_own
        result.hub_api |= bool(own & set(g.members["conn-hub-api"]))
        result.decode_check |= bool(own & set(g.members["conn-decode-check"]))
    if seeds or whole:
        g = graph()
        # A whole workspace seeds its own members; the path packages it borrows from another
        # workspace are not changed by it.
        affected = g.affected(seeds | {f for key in whole for f in g.members[key]})
        for key in whole:
            affected |= set(g.members[key])
        result.affected |= affected
        core = g.members["conn-core"]
        if "conn-core" in whole:
            result.core.add("")
        else:
            result.core |= {core[f] for f in affected if f in core}
        result.gpui |= bool(affected & set(g.members["conn-desktop"]))
        srv = g.members["conn-server"]
        if "conn-server" in whole:
            result.server = True
            result.server_packages.add("")
        else:
            srv_affected = {srv[f] for f in affected if f in srv}
            if srv_affected:
                result.server = True
                result.server_packages |= srv_affected
        result.hub_api |= bool(affected & set(g.members["conn-hub-api"]))
        result.decode_check |= bool(affected & set(g.members["conn-decode-check"]))
        # The committed Swift bindings are generated from conn-ffi's build, not its tests.
        built = g.built(seeds | {f for key in whole for f in g.members[key]})
        if CONN_FFI in built or "conn-core" in whole:
            result.ios = True
            result.ios_rust = True
    result.server_release |= result.server
    # tools/check.sh --group rust runs decode-check itself; the standalone job is for the rest.
    result.decode_check &= not result.server
    if surfaced and not result.jobs():
        # A path that a check reads selected none: the selector is wrong, so run everything.
        reference = everything(root, f"selected no check for {surfaced[0]}")
        reference.orbit_paths, reference.unknown = result.orbit_paths, result.unknown
        return reference
    return result


# ---------------------------------------------------------------- failure attribution

# The scope the plan job publishes for the Hub (docs/flows/task/publish-and-merge.mmd): which packages and test
# suites a pull request's complete diff can break. The Hub reads it as data. It also reads the pull request's paths
# from GitHub, so a scope that misses one, or that a changed planner wrote, never proves a failure unrelated.
SCOPE_VERSION = 1
SCOPE_BYTES = 256 * 1024
# A change here can change the scope itself. The Hub holds the same list (ext-tasks, pulls/attribution.rs).
PLANNER_INPUTS = (".github/", "tools/ci-plan/", "monorepo/")
# The aggregate the base branch requires, and the names GitHub shows for the check jobs it needs through
# Checks verdict. A name that ends in " / " covers a called workflow's jobs, one that ends in " (" a matrix.
SCOPE_AGGREGATE = "Required checks"
CHECK_JOB_NAMES = {
    "lint": "Format and planner tests",
    "rust": "Rust tests (",
    "rust-clippy": "Rust clippy and audit",
    "nats": "NATS integration (",
    "macos-agent": "macOS agent",
    "macos-ipc": "macOS IPC / ",
    "remote-control": "Remote Control",
    "screen-helpers": "Remote Control Swift tests",
    "docs": "Docs",
    "tooling": "CI and monorepo tooling",
    "conn-gpui": "Conn core and GPUI / ",
    "conn-server-checks": "Conn Server checks / ",
    "conn-server-ci": "Conn Server CI / ",
    "conn-checks": "Conn panels, API, contracts and docs / ",
    "conn-ios": "Conn iOS / ",
}
# Test suites that name no Cargo package: the job, the folder of their unittest modules and the prefix `unittest`
# gives them there, and the paths they test. One job runs several, so the job alone says nothing. A suite that is
# not here, or whose inputs did not change, leaves its failure to recent history or a person.
UNITTEST_SUITES = (
    ("lint", "tools/ci-plan", "", ("tools/ci-plan/", ".github/")),
    ("tooling", "monorepo", "monorepo.", PLANNER_INPUTS),
    ("tooling", "tools/static-php", "", STATIC_PHP),
    ("tooling", "proofs/offline", "", PROOFS_OFFLINE),
    ("tooling", "tools/provider-proofs/ai-router-release", "",
     ("tools/provider-proofs/ai-router-release/", "crates/core-yaml/core.yaml")),
    ("tooling", "tools/provider-proofs/managed-cli", "",
     ("tools/provider-proofs/managed-cli/", "crates/core-yaml/core.yaml")),
    ("tooling", "contracts/hub-inventory", "contracts.hub-inventory.", ("contracts/hub-inventory/",)),
    ("docs", "docs/flows", "", ("docs/flows/", "tools/sequence-diagram/")),
)
# Jobs whose one Swift package is all they test, and the bun tests, whose identity starts with their file.
OTHER_SUITES = (
    ("macos-ipc", ("xctest", "swift-testing", "swiftc"), "", (MACOS_APP, REMOTE_CONTROL_AGENT)),
    ("screen-helpers", ("xctest", "swift-testing", "swiftc"), "", (SCREEN_HELPER + "/", SCREEN_PROTOCOL_VECTORS)),
    ("tooling", ("bun",), "proofs/offline/", PROOFS_OFFLINE),
)


def planner_inputs(paths: set[str]) -> set[str]:
    return {p for p in paths if p.startswith(PLANNER_INPUTS)}


def unittest_prefixes(root: Path) -> dict[tuple[str, str], set[str]]:
    """How the identities of each suite's tests start, by (job, folder). Two folders of one job can both have a
    `test_check.py`: those are told apart by their classes, and a class both have names neither suite."""
    modules = {(job, folder): {f"{prefix}{path.stem}": path for path in (root / folder).glob("test_*.py")}
               for job, folder, prefix, _ in UNITTEST_SUITES}

    def classes(path):
        try:
            tree = ast.parse(path.read_text())
        except (OSError, SyntaxError, UnicodeDecodeError):
            return set()
        return {node.name for node in tree.body if isinstance(node, ast.ClassDef)}

    result = {}
    for (job, folder), own in modules.items():
        others = [found for key, found in modules.items() if key[0] == job and key[1] != folder]
        result[job, folder] = prefixes = set()
        for module, path in own.items():
            twins = [found[module] for found in others if module in found]
            if twins:
                shared = set().union(*map(classes, twins))
                prefixes.update(f"{module}.{name}." for name in classes(path) - shared)
            else:
                prefixes.add(f"{module}.")
    return result


def scope_suites(root: Path, paths: set[str]) -> list[dict]:
    """The suites whose own inputs `paths` change. An edit of a called workflow relates to that workflow's jobs."""
    def changed(inputs):
        return any(path == p or (p.endswith("/") and path.startswith(p)) for path in paths for p in inputs)

    prefixes = unittest_prefixes(root)
    suites = [(CHECK_JOB_NAMES[job], "unittest", prefix)
              for job, folder, _, inputs in UNITTEST_SUITES if changed(inputs)
              for prefix in prefixes[job, folder]]
    suites += [(CHECK_JOB_NAMES[job], suite, prefix)
               for job, names, prefix, inputs in OTHER_SUITES if changed(inputs) for suite in names]
    suites += [(CHECK_JOB_NAMES[SCOPED_WORKFLOWS[path]], "", "") for path in paths
               if SCOPED_WORKFLOWS.get(path) in CHECK_JOB_NAMES]
    return [{"job": job, "suite": suite, "prefix": prefix} for job, suite, prefix in sorted(set(suites))]


def attribution_scope(identity: dict, root: Path, paths: set[str], graphs: Graphs, selection: Selection, *,
                      orbit_known: set[str], orbit_direct: set[str], orbit_affected: set[str]) -> dict:
    """The published scope. `selection` is of `paths` without the planner's own inputs, whose edits select every
    check and would call every package affected. `complete` is false when even those paths selected everything."""
    names = {folder: name for members in graphs.members.values() for folder, name in members.items()}
    direct = orbit_direct | {names[f] for f in selection.direct if f in names}
    related = orbit_affected | direct | {names[f] for f in selection.affected if f in names}
    known = orbit_known | set(names.values())
    # The service is its own Cargo workspace of one package, outside both products' graphs.
    service = root / REMOTE_CONTROL / "Cargo.toml"
    if service.exists():
        package = tomllib.loads(service.read_text())["package"]["name"]
        known.add(package)
        if any(remote_control_input(p) and not under(p, SCREEN_HELPER) for p in paths):
            related.add(package)
    return {
        "version": SCOPE_VERSION,
        **identity,
        "paths": sorted(paths),
        "complete": not selection.full,
        "aggregate": SCOPE_AGGREGATE,
        "contributors": sorted(CHECK_JOB_NAMES.values()),
        "suites": scope_suites(root, paths),
        "direct": sorted(direct & known),
        "related": sorted(related & known),
        "known": sorted(known),
    }
