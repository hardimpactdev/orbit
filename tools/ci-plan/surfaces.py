"""Which checks a change needs, for both products: the one selector CI and agents share.

`plan.py` keeps Orbit's package and release planning for the root workspace. This module maps
every changed path to the surfaces it can affect, across both products:

- Conn's Cargo workspaces through their resolved `cargo metadata` graphs, read from each
  workspace's own directory (its toolchain and `.cargo/config.toml` apply). Path dependencies
  cross workspaces (core uses server crates, Desktop uses core crates, decode-check uses
  `conn-ws`), so dependents are followed over the union of the graphs, keyed by package folder.
- Explicit edges that no Cargo graph shows: schema inputs, the NATS wire Orbit and Conn share,
  the SDK host, panels, fixtures and the CI definitions themselves.
- Unknown paths are conservative: an unknown path inside a Conn workspace selects that whole
  workspace (a deleted or renamed crate lands here), an unknown path elsewhere in `conn/` or a
  new top-level entry selects every check, and so does a change to the selector, the CI
  definitions or the import record (its prose guide, monorepo/README.md, excepted).

`monorepo/check.py` runs the same selection locally; CI runs it through `plan.py`.
"""

from __future__ import annotations

from collections import defaultdict, deque
from dataclasses import dataclass, field
import fnmatch
import json
import os
from pathlib import Path, PurePosixPath
import posixpath
import re
import subprocess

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
    CargoWorkspace("conn-gateway-api", "conn/apps/server/crates/conn-gateway-api"),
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

# The CI definitions and the selector. A change here runs every check, cold.
TRUSTED_PREFIXES = (
    ".github/workflows/ci.yml",
    ".github/workflows/conn-server-checks.yml",
    ".github/workflows/conn-server-ci.yml",
    ".github/workflows/conn-gpui-checks.yml",
    ".github/workflows/conn-checks.yml",
    ".github/workflows/conn-ios-checks.yml",
    ".github/workflows/macos-ipc.yml",
    "tools/ci-plan/",
    "monorepo/",
)
# The cross-product guide is prose inside monorepo/: no check, build or test reads it, and
# neither docs site includes it. Exact path only; every other monorepo/ file stays trusted.
TRUSTED_PROSE = ("monorepo/README.md",)

# Orbit sources that define the NATS wire Conn speaks (subjects, messages, the realtime config).
# Conn reaches them over the network, not a path dependency: conn-orbit decodes Orbit's record
# envelopes itself and conn-server pulls TARGET_NOTICES, each through its own async-nats client
# (the orbit-php orbit-nats pin is retired). So every direct async-nats user is a wire user.
NATS_WIRE = ("crates/proto/", "crates/gateway-websockets/")
NATS_CRATE = "async-nats"
# Schema inputs: Orbit's API document, the shared fixtures both products decode, and the checker
# that proves them from served bytes to generated client (contracts/check-gateway-api.sh).
SCHEMAS = ("docs/openapi.json",)
GATEWAY_API_INPUTS = ("contracts/*.json", "contracts/check-gateway-api.sh")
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
CONTRACTS_INERT = ("contracts/README.md", "contracts/*/PROVENANCE.md")
# The crates the document's derived slots come from: the definitions (gateway-operations) and the
# offline exporter (gateway-openapi) that writes them into docs/openapi.json. A change to either
# can change what the document must hold, so it runs every check of the document's consumers, not
# only their Cargo users: the Gateway API contract (step 0 exports twice and compares, then the
# served bytes, every pin, Orbit's fixture answers and conn-gateway-api regenerated, and the
# exporter's check-shape.sh) and the TypeScript bridge's check. The exporter is in no product's
# Cargo graph, so it builds and releases nothing else.
DOCUMENT_SOURCES = ("contracts/gateway-operations/", "contracts/gateway-openapi/")
# Files outside contracts/typescript/ that its check reads: the document it exports from (step 1
# checks the export is current) and the shared fixture its runtime tests decode.
TYPESCRIPT_INPUTS = ("docs/openapi.json", "contracts/conn-session.json")
# conn-gateway-api is standalone, and conn-orbit and conn-server use its library by path (no
# `gen`). Every file in it, the generator and its inputs included, is in that path package, so the
# Cargo graphs carry it to the core, Desktop, iPhone and Server checks. The generator writes the
# library's checked-in src/types.rs and src/ops.rs, so no file of the crate is narrowed. Its third
# input is the Gateway document that `openapi.source` names: that also seeds the crate.
GATEWAY_API = "conn/apps/server/crates/conn-gateway-api"
GATEWAY_API_DOCUMENT = "docs/openapi.json"

BUNDLED_PANELS = "conn/apps/gpui/panels/bundled-panels.txt"
# Conn Desktop's project actions, read at the opened root: Conn's own and the combined repository's.
PROJECT_ACTION_FILES = ("t3.json", "conn/t3.json")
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
# The static PHP definition, its pins and the build and proof scripts, whose tests also read the
# publishing workflow. Validated in tooling; static-php.yml builds, proves and publishes on main.
STATIC_PHP = ("tools/static-php/", ".github/workflows/static-php.yml")
RELEASE_TOOL_WORKFLOWS = ".github/workflows/"

# The iPhone app's standalone prose: outside every Xcode target (project.yml lists the sources),
# the scripts' inputs and both docs sites. test_surfaces checks that the project files never name
# them. Everything else under conn/apps/ios/ selects the iOS checks.
IOS_DOCS = ("conn/apps/ios/*.md", "conn/apps/ios/docs/*.md", "conn/apps/ios/scripts/thread-qa/README.md")
# Paths that no check reads. Each entry is deliberate; anything unlisted is conservative.
CONN_INERT = (
    "conn/*.md", "conn/LICENSE", "conn/t3.json", "conn/.gitignore",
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
    "apps/**", "crates/**", "dev/**", "docs/**", "node/**", "swamp/**", "tools/**",
    ".agents/**", ".claude/**", ".config/**", ".github/**", "contracts/**",
    "AGENTS.md", "AGENTS.orbit.md", "CLAUDE.md", "README.md", "LICENSE", ".gitignore", "t3.json",
    "Cargo.toml", "Cargo.lock", "clippy.toml", "rust-toolchain.toml", *TRUSTED_PROSE,
)

# Root CI jobs that check (not release). plan.py emits a subset; gate.py requires exactly it.
def is_prose(path: str) -> bool:
    """The exempt standalone prose: TRUSTED_PROSE and IOS_DOCS, which no CI job reads."""
    return path in TRUSTED_PROSE or any(match(path, pattern) for pattern in IOS_DOCS)


CHECK_JOBS = ("rust", "nats", "macos-agent", "macos-ipc", "docs", "swamp", "tooling",
              "conn-gpui", "conn-server-checks", "conn-server-ci", "conn-checks", "conn-ios")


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


def under(path: str, folder: str) -> bool:
    return folder in (".", "") or path == folder or path.startswith(folder + "/")


# ---------------------------------------------------------------- compile-time includes

# `include_str!`/`include_bytes!` of a literal path, relative to the source file or to
# CARGO_MANIFEST_DIR (the same forms plan.py reads for Orbit).
INCLUDE = re.compile(
    r'\binclude_(?:str|bytes)!\s*\(\s*'
    r'(?:(concat!\s*\(\s*env!\("CARGO_MANIFEST_DIR"\)\s*,\s*))?"([^"\\]+)"'
)
SKIP_DIRS = {"target", "node_modules", ".refs", ".git", "dist"}
_INCLUDES: dict[Path, dict[str, set[str]]] = {}


def included_by(root: Path) -> dict[str, set[str]]:
    """Every path a Conn or contracts Rust source includes at compile time -> the including files.

    A file such as a panel's conn-panel.json can be a panel's own file and a Rust crate's input
    at once; its crate must build and test when it changes, is renamed or is deleted (the include
    still names the old path). The contract crates include Orbit's docs/openapi.json and the
    shared fixtures (the exporter's tests prove the checked-in document is its output)."""
    key = Path(root).resolve()
    if key not in _INCLUDES:
        index: dict[str, set[str]] = defaultdict(set)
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
                for match in INCLUDE.finditer(text):
                    if match[1]:
                        manifest = next((parent for parent in source.parents
                                         if (parent / "Cargo.toml").exists()), None)
                        if manifest is None:
                            continue
                        base = manifest.relative_to(key).as_posix()
                        target = posixpath.normpath(posixpath.join(base, match[2].lstrip("/")))
                    else:
                        target = posixpath.normpath(posixpath.join(posixpath.dirname(relative), match[2]))
                    index[target].add(relative)
        _INCLUDES[key] = dict(index)
    return _INCLUDES[key]


# ---------------------------------------------------------------- Cargo graphs


class Graphs:
    """The union of Conn's resolved Cargo graphs, keyed by package folder."""

    def __init__(self, documents: dict[str, dict], root: Path):
        self.members: dict[str, dict[str, str]] = {}  # workspace -> {folder: name}
        self.packages: dict[str, set[str]] = defaultdict(set)  # workspace -> path package folders
        self.normal: dict[str, set[str]] = defaultdict(set)  # folder -> dependent folders
        self.dev: dict[str, set[str]] = defaultdict(set)
        self.nats_users: set[str] = set()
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
                    if target["name"] == NATS_CRATE and target.get("source") and kinds & {None, "build"}:
                        self.nats_users.add(dependent)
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


def load_graphs(root: Path) -> Graphs:
    return Graphs({ws.key: cargo_metadata(root, ws.dir) for ws in CONN_WORKSPACES}, root)


# ---------------------------------------------------------------- selection


@dataclass
class Selection:
    orbit_paths: set[str] = field(default_factory=set)  # handed to plan.py
    core: set[str] = field(default_factory=set)  # conn/ workspace members; "" = whole workspace
    gpui: bool = False  # Desktop workspace on macOS (whole workspace)
    server: bool = False  # tools/check.sh groups rust and flows
    server_release: bool = False  # the production musl build
    gateway_api: bool = False  # contracts/check-gateway-api.sh: served document to generated client
    contracts: bool = False  # contracts/ workspace fmt/clippy/test and the Cargo boundary check
    typescript: bool = False  # contracts/typescript/check.sh, in the panels lane (Node and Bun)
    decode_check: bool = False  # standalone; the server checks already run it
    panels: set[str] = field(default_factory=set)  # folders under conn/
    bundle: bool = False
    panel_starter: bool = False
    overlay: bool = False  # the annotation overlay browser tests (node + Chrome)
    conn_docs: bool = False
    ios: bool = False  # bindings on Linux, core and DesignKit-free Swift on hosted macOS
    tooling: bool = False  # ci-plan and monorepo tests, verify-import, actionlint
    release_tools: bool = False  # Conn Server's release-tool Node suite (in tooling unless the server checks run)
    macos_ipc: bool = False  # Orbit's macOS app: OrbitCore IPC tests and the onboarding state
    static_php: bool = False  # static PHP definition, pins and script tests (in tooling)
    full: list[str] = field(default_factory=list)  # why every check runs
    clean: bool = False  # run without restored caches
    unknown: list[str] = field(default_factory=list)

    def conn_jobs(self) -> dict:
        core = "--workspace" if "" in self.core else " ".join(sorted(self.core))
        return {
            "conn_core": bool(self.core),
            "conn_core_packages": core,
            "conn_gpui_macos": self.gpui,
            "conn_server": self.server,
            "conn_server_release": self.server_release,
            "conn_gateway_api": self.gateway_api,
            "conn_contracts": self.contracts,
            "conn_typescript": self.typescript,
            "conn_decode_check": self.decode_check,
            "conn_panels": json.dumps(sorted(self.panels), separators=(",", ":")),
            "conn_bundle": self.bundle,
            "conn_panel_starter": self.panel_starter,
            "conn_overlay": self.overlay,
            "conn_docs": self.conn_docs,
            "conn_ios": self.ios,
            "conn_release_tools": self.release_tools and not self.server,
            "static_php": self.static_php,
        }

    def jobs(self) -> set[str]:
        jobs = set()
        if self.tooling or self.static_php or (self.release_tools and not self.server):
            jobs.add("tooling")
        if self.macos_ipc:
            jobs.add("macos-ipc")
        if self.core or self.gpui:
            jobs.add("conn-gpui")
        if self.server:
            jobs.add("conn-server-checks")
        if self.server_release:
            jobs.add("conn-server-ci")
        if (self.gateway_api or self.contracts or self.typescript or self.decode_check or self.panels or self.bundle
                or self.panel_starter or self.overlay or self.conn_docs):
            jobs.add("conn-checks")
        if self.ios:
            jobs.add("conn-ios")
        return jobs


def panel_folders(root: Path) -> list[str]:
    """Bundled panels, relative to conn/."""
    lines = (root / BUNDLED_PANELS).read_text().splitlines()
    return [line.split("#")[0].strip() for line in lines if line.split("#")[0].strip()]


def everything(root: Path, reason: str, *, clean: bool = False) -> Selection:
    """Every check: the reference that a selection is compared with."""
    return Selection(
        orbit_paths=set(), core={""}, gpui=True, server=True, server_release=True,
        gateway_api=True, contracts=True, typescript=True, decode_check=False, panels=set(panel_folders(root)), bundle=True,
        panel_starter=True, overlay=True, conn_docs=True, ios=True, tooling=True,
        macos_ipc=True, static_php=True, full=[reason], clean=clean,
    )


def select(paths: set[str], root: Path, graphs=None) -> Selection:
    """`graphs` is a Graphs or a callable returning one; it is read only when a Rust path needs it."""
    paths = {p for p in paths if p}
    if len(paths) > LARGE_DIFF:
        # An import: whatever the paths are, CI definitions among them or not, it runs cold.
        result = everything(root, f"{len(paths)} changed paths (over {LARGE_DIFF})", clean=True)
        result.orbit_paths = {p for p in paths if not under(p, "conn")}
        return result
    loaded = graphs if isinstance(graphs, Graphs) else None

    def graph():
        nonlocal loaded
        if loaded is None:
            loaded = graphs() if callable(graphs) else load_graphs(root)
        return loaded

    result = Selection()
    seeds: set[str] = set()  # package folders
    whole: set[str] = set()  # workspace keys
    bundled = None
    surfaced: list[str] = []  # paths that matched a rule which must select a check

    for path in sorted(paths):
        if path not in TRUSTED_PROSE and any(
                path == p or (p.endswith("/") and path.startswith(p)) for p in TRUSTED_PREFIXES):
            result.full.append(f"CI definition or selector changed: {path}")
            result.clean = True
        if path.startswith(".github/"):
            result.tooling = True  # actionlint reads every workflow and its config
        if path.startswith(RELEASE_TOOL_WORKFLOWS):
            result.release_tools = True  # workflows.test.mjs reads every workflow
        if path.startswith(MACOS_APP) or path == ".github/workflows/macos-ipc.yml":
            result.macos_ipc = True
        if path.startswith(STATIC_PHP):
            result.static_php = True
        if path in PROJECT_ACTION_FILES:
            result.tooling = True  # monorepo/test_check.py keeps the two files equivalent
        if path == PLANNER_LAUNCHER:
            result.tooling = True  # test_planner_reuse.py starts the planner as this file does
        if path in SERVER_RELEASE_WORKFLOWS:
            # tools/check.sh compares its toolchain pin; the release itself is not CI's.
            result.server = True
            if not under(path, "conn"):
                result.orbit_paths.add(path)
                continue
        if PurePosixPath(path).name in ("Cargo.toml", "Cargo.lock"):
            # A manifest or lockfile can add a path edge between the products or a retired
            # source: contracts/check_boundaries.py reads every workspace's graph.
            result.contracts = True
        if not under(path, "conn"):
            result.orbit_paths.add(path)
            api_input = any(path == s or (s.endswith("/") and path.startswith(s)) for s in SCHEMAS) \
                or any(match(path, pattern) for pattern in GATEWAY_API_INPUTS)
            if api_input:
                result.gateway_api = True
                if path == GATEWAY_API_DOCUMENT:
                    # The generator's input: what conn-gateway-api's users build from.
                    seeds.add(GATEWAY_API)
                    surfaced.append(path)
            inert = any(match(path, pattern) for pattern in CONTRACTS_INERT)
            if path.startswith(DOCUMENT_SOURCES) and not inert:
                result.contracts = result.gateway_api = result.typescript = True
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
                if not {"tests", "benches", "examples"} & set(PurePosixPath(source).parts[2:]):
                    package = next((found for key in graph().packages
                                    if (found := graph().package_of(key, source)) is not None), None)
                    if package is not None:
                        seeds.add(package)
            if not api_input and under(path, CONTRACTS.dir) and not path.startswith(TYPESCRIPT) \
                    and not inert:
                # The contracts workspace, its crates and the boundary check. A contract crate
                # is a path package in the workspaces that use it, so its dependents follow.
                result.contracts = True
                package = next((found for key in graph().packages
                                if (found := graph().package_of(key, path)) is not None), None)
                if package is not None:
                    seeds.add(package)
                    surfaced.append(path)
            if path.startswith(NATS_WIRE):
                seeds |= graph().nats_users
            if not any(match(path, pattern) for pattern in ORBIT_KNOWN):
                result.full.append(f"unknown top-level path: {path}")
                result.unknown.append(path)
            continue

        # ------------------------------------------------ conn/
        hit = False
        # A Rust crate that includes this path at compile time builds and tests again, whatever
        # other rule (a panel's, an inert one) the path also matches.
        for source in sorted(included_by(root).get(path, ())):
            ws = next((w for w in CONN_WORKSPACES if under(source, w.dir)), None)
            package = graph().package_of(ws.key, source) if ws is not None else None
            if package is None:
                result.full.append(f"included by {source}, outside every Conn package: {path}")
                continue
            seeds.add(package)
            surfaced.append(path)
        if path in CONN_ALL:
            whole.update(ws.key for ws in CONN_WORKSPACES)
            result.panels.update(panel_folders(root))
            result.bundle = result.panel_starter = result.overlay = result.conn_docs = True
            result.ios = result.server = True
            hit = True
        if path in CONN_WIDE:
            whole.update(ws.key for ws in CONN_WORKSPACES)
            hit = True
        if path.startswith(SERVER_WIDE_PREFIXES):
            whole.update({"conn-server", "conn-gateway-api", "conn-decode-check"})
            hit = True
        if path.startswith("conn/apps/server/helpers/sdk-host/"):
            result.server = result.server_release = True
            hit = True
        if path.startswith("conn/apps/server/fixtures/sessions/"):
            result.decode_check = True
            hit = True
        if path.startswith(GATEWAY_API + "/"):
            result.gateway_api = True
        if path in SERVER_RELEASE_WORKFLOWS:
            hit = True
        if path.startswith(RELEASE_TOOLS):
            # Their suite only: never the server workspace, its dependents or its builds.
            result.release_tools = True
            hit = True
        if path.startswith("conn/apps/gpui/panels/"):
            if bundled is None:
                bundled = panel_folders(root)
            rel = path.removeprefix("conn/")
            for panel in bundled:
                if rel.startswith(panel + "/"):
                    result.panels.add(panel)
            if path == BUNDLED_PANELS:
                result.panels.update(bundled)
            elif not any(rel.startswith(panel + "/") for panel in bundled):
                # A panel that is not bundled (or a new one): check it if it is a package.
                parts = PurePosixPath(rel).parts
                if len(parts) > 4 and (root / "conn" / Path(*parts[:4]) / "package.json").exists():
                    result.panels.add("/".join(parts[:4]))
            result.bundle = True
            hit = True
        if path == "conn/apps/gpui/scripts/stage-panels.sh":
            result.panels.update(bundled if bundled is not None else panel_folders(root))
            result.bundle = True
            hit = True
        if path.startswith("conn/tools/panel-starter/"):
            result.panel_starter = True
            hit = True
        if path.startswith("conn/apps/gpui/crates/conn-panel-browser/"):
            result.overlay = True
        if path.startswith("conn/apps/ios/") and not is_prose(path):
            result.ios = True
            surfaced.append(path)
            hit = True
        if path.startswith("conn/docs/"):
            result.conn_docs = True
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

    if seeds or whole:
        g = graph()
        # A whole workspace seeds its own members; the path packages it borrows from another
        # workspace are not changed by it.
        affected = g.affected(seeds | {f for key in whole for f in g.members[key]})
        for key in whole:
            affected |= set(g.members[key])
        core = g.members["conn-core"]
        if "conn-core" in whole:
            result.core.add("")
        else:
            result.core |= {core[f] for f in affected if f in core}
        result.gpui |= bool(affected & set(g.members["conn-desktop"]))
        result.server |= bool(affected & set(g.members["conn-server"]))
        result.gateway_api |= bool(affected & set(g.members["conn-gateway-api"]))
        result.decode_check |= bool(affected & set(g.members["conn-decode-check"]))
        # The committed Swift bindings are generated from conn-ffi's build, not its tests.
        built = g.built(seeds | {f for key in whole for f in g.members[key]})
        result.ios |= CONN_FFI in built or "conn-core" in whole
    result.server_release |= result.server
    # tools/check.sh --group rust runs decode-check itself; the standalone job is for the rest.
    result.decode_check &= not result.server
    if surfaced and not result.jobs():
        # A path that a check reads selected none: the selector is wrong, so run everything.
        reference = everything(root, f"selected no check for {surfaced[0]}")
        reference.orbit_paths, reference.unknown = result.orbit_paths, result.unknown
        return reference
    return result
