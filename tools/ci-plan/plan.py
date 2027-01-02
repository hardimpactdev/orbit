"""Plan CI and release builds from the resolved workspace and a Git diff."""

import argparse
from collections import defaultdict, deque
from dataclasses import dataclass, field
from functools import cached_property
import hashlib
import json
import os
import posixpath
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys
import tarfile
import tempfile
import tomllib

import publishing
import surfaces

# Bump when historical planners can no longer identify the release packages.
# Planners without this declaration use the original layout (0).
PLANNER_LAYOUT_VERSION = 1

# The isolated fleet launcher checks this declaration in the trusted planner.
RELEASES_ONLY_FLAG = "--releases-only"
TARGET = "x86_64-unknown-linux-gnu"
PROOF = "orbit-slice6-proof"
# Published Linux release token -> Cargo package, in release output order.
RELEASE_PACKAGES = {
    "orbit-hub": "orbit-hub",
    "orbit-agent": "orbit-agent",
    "orbit-dns": "orbit-dns",
    "orbit-bus": "orbit-bus",
}
BINARIES = tuple(RELEASE_PACKAGES)
# The standalone DNS server and message bus read no NATS and stay out of the agent shard.
NATS_PACKAGES = {
    "orbit-agent", "orbit-ext-ai-router", "orbit-hub", "orbit-hub-core", "orbit-hub-projects",
    "orbit-hub-schedules", "orbit-hub-websockets", "orbit-proto",
}
NO_NATS = {RELEASE_PACKAGES["orbit-dns"], RELEASE_PACKAGES["orbit-bus"]}
# Dynamic sharding splits for hosted Linux runners so full-workspace runs fan out across free
# GitHub Team slots while small single-crate PRs only spawn the shard(s) they actually touch.
# Any crate not in `orbit-hub` or AGENT_SHARD_PACKAGES automatically lands in the `crates`
# shard so newly added workspace crates can never be missed.
AGENT_SHARD_PACKAGES = frozenset({
    "orbit-agent", "orbit-agent-tools", "orbit-agent-vpn", "orbit-caddy", "orbit-command",
    "orbit-firewall", "orbit-host", "orbit-incus", "orbit-power", PROOF,
})
EXT_SHARD_PACKAGES = frozenset({
    "orbit-ext-ai-router", "orbit-ext-analytics", "orbit-ext-conn", "orbit-ext-documents",
    "orbit-ext-metrics", "orbit-ext-probe", "orbit-ext-probe-dependent",
    "orbit-ext-tasks", "orbit-ext-upcloud", "orbit-ext-vault", "orbit-extension",
    "orbit-github-api", "orbit-github-repository", "orbit-broker-handoff", "orbit-hub-operations",
})
NATS_CORE_PACKAGES = frozenset({
    "orbit-hub-core", "orbit-hub-projects", "orbit-hub-schedules",
    "orbit-hub-websockets", "orbit-proto",
})
# orbit-hub's tests alone are over half of the workspace's test time. `slice` deals them out in turn, so slow
# neighbours in one module land on different runners; `hash` left one shard with twice another's test time.
HUB_SHARDS = 4
CONFIG = surfaces.RUST_BUILD_CONFIG
# The feature-gated Core YAML binary does not ship. Its sources select its offline
# checks. Library and catalog changes also select downstream consumers.
CORE_YAML = "orbit-core-yaml"
CORE_YAML_BINS = ("crates/core-yaml/src/bin/nightly/",)
# Files the agent provisions a node with live in crates/agent/assets; node/ keeps only its map. Anything else
# added under node/ runs the agent's tests, whose provisioning shell guard reads every file there, and releases
# nothing.
NODE_FILES = "node/"
# Packaging inputs for the macOS `Orbit Agent.app` bundle built by `release-agent-darwin`.
# Changing either must rebuild Darwin Agent (and triggers `orbit-agent` release selection).
DARWIN_AGENT_PACKAGING = frozenset({
    "scripts/package-orbit-agent-app.sh",
    "apps/macos/Resources/Orbit.icns",
})
TEST_CONFIG = {"clippy.toml", ".clippy.toml", ".config/nextest.toml", ".github/workflows/ci.yml"}
INCLUDE = re.compile(
    r'\binclude_(?:str|bytes)!\s*\(\s*'
    r'(?:(concat!\s*\(\s*env!\("CARGO_MANIFEST_DIR"\)\s*,\s*))?"([^"\\]+)"'
)
DOC_LINE = re.compile(r'^\s*//[!/](.*)$')
DOC_INCLUDE = re.compile(r'#\[doc\s*=\s*(?:include_str!|[^\]]*```)')
BLOCK_DOC = re.compile(r'/\*[*!][\s\S]*?\*/')
NON_RUST_DOC_TAGS = frozenset({
    "text", "txt", "plain", "sh", "bash", "shell", "zsh", "console",
    "json", "yaml", "yml", "toml", "sql", "html", "css", "js", "ts",
    "md", "markdown", "diff", "xml", "http", "ini", "csv", "mermaid",
    "ignore",
})


def has_rust_doctests(root, folder):
    """True if `folder` has a doc comment with an executable/compiled Rust code block.

    Falls back to True when `folder` has no `.rs` files on disk (synthetic unit-test metadata)."""
    base = Path(root) / folder
    if not base.is_dir():
        return True
    sources = list(base.rglob("*.rs"))
    if not sources:
        return True
    for source in sources:
        try:
            text = source.read_text()
        except (OSError, UnicodeDecodeError):
            continue
        if DOC_INCLUDE.search(text):
            return True
        for block in BLOCK_DOC.finditer(text):
            if "```" in block.group(0):
                return True
        in_fence = False
        prev_blank_doc = False
        for line in text.splitlines():
            m = DOC_LINE.match(line)
            if not m:
                in_fence = False
                prev_blank_doc = False
                continue
            body = m.group(1)
            stripped = body.strip()
            if stripped.startswith("```"):
                if in_fence:
                    in_fence = False
                else:
                    in_fence = True
                    tags = {t.strip().lower() for t in re.split(r"[,\s]+", stripped[3:]) if t.strip()}
                    if not (tags & NON_RUST_DOC_TAGS):
                        return True
                prev_blank_doc = False
                continue
            if not in_fence:
                if prev_blank_doc and body.startswith("     ") and stripped:
                    return True
                prev_blank_doc = stripped == ""
    return False


def run(*args, cwd=None):
    return subprocess.check_output(args, cwd=cwd)


def metadata(root):
    return Workspace(root, json.loads(run(
        "cargo", "metadata", "--locked", "--format-version", "1",
        "--filter-platform", TARGET, cwd=root
    )))


def read_toml(path):
    return tomllib.loads(path.read_text())


def release_manifest(document):
    """Ignore dev dependency declarations and test-only Cargo targets."""
    def production(table):
        return {key: value for key, value in table.items()
                if key not in {"dev-dependencies", "dev_dependencies", "test", "bench", "example"}}

    manifest = production(document)
    if "target" in manifest:
        manifest["target"] = {
            platform: production(table) for platform, table in manifest["target"].items()
            if production(table)
        }
        if not manifest["target"]:
            del manifest["target"]
    for key in ("autotests", "autobenches", "autoexamples"):
        manifest.get("package", {}).pop(key, None)
    return manifest


def root_release_config(document):
    # Workspace membership and dependency aliases alone don't change release
    # bytes. Resolved dependencies and inherited declarations are compared below.
    workspace = document.get("workspace", {})
    release = document.get("profile", {}).get("release", {})
    return release, workspace.get("package"), workspace.get("lints")


# Shared with the selector, which tells a test-only reader of a fixture from a build input the same way.
test_path = surfaces.test_path
inline_test_spans = surfaces.inline_test_spans


class Workspace:
    def __init__(self, root, data):
        self.root = root
        packages = {p["id"]: p for p in data["packages"]}
        self.members = {
            pk: (packages[pk]["name"],
                 Path(packages[pk]["manifest_path"]).relative_to(root).parent.as_posix())
            for pk in data["workspace_members"]
        }
        self.paths = dict(self.members.values())
        self.normal = defaultdict(set)
        self.dev = defaultdict(set)
        self.dependencies = defaultdict(set)
        self.nodes = {node["id"]: node for node in data["resolve"]["nodes"]}
        self.packages = packages
        for pk, node in self.nodes.items():
            for dep in node["deps"]:
                if any(kind["kind"] in {None, "build"} for kind in dep["dep_kinds"]):
                    self.dependencies[pk].add(dep["pkg"])
                    if pk in self.members and dep["pkg"] in self.members:
                        self.normal[self.members[dep["pkg"]][0]].add(self.members[pk][0])
                if pk in self.members and dep["pkg"] in self.members and any(
                    kind["kind"] == "dev" for kind in dep["dep_kinds"]
                ):
                    self.dev[self.members[dep["pkg"]][0]].add(self.members[pk][0])

    @cached_property
    def doctests(self):
        return {
            name for pk, (name, folder) in self.members.items()
            if any(target["doctest"] for target in self.packages[pk].get("targets", []))
            and has_rust_doctests(self.root, folder)
        }

    def release_inputs(self, name):
        pk = next(pk for pk, (member, _) in self.members.items() if member == name)
        reachable = closure({pk}, self.dependencies)
        lock = {
            (p["name"], p["version"], p.get("source")): p.get("checksum")
            for p in read_toml(self.root / "Cargo.lock")["package"]
        }
        return {
            (p["name"], p["version"], p.get("source"),
             lock.get((p["name"], p["version"], p.get("source"))))
            for dep in reachable for p in [self.packages[dep]]
        }

    def declarations(self, name):
        pk = next(pk for pk, (member, _) in self.members.items() if member == name)
        return [
            {key: value for key, value in dep.items() if key != "path"} |
            {"path": (Path(dep["path"]).relative_to(self.root).as_posix()
                      if dep.get("path") else None)}
            for dep in self.packages[pk]["dependencies"] if dep["kind"] != "dev"
        ]

    def _include_entries(self):
        cached = getattr(self, "_cached_include_entries", None)
        if cached is not None:
            return cached
        entries = []
        for name, path in self.paths.items():
            base_dir = self.root / path
            if not base_dir.is_dir():
                continue
            for source in base_dir.rglob("*.rs"):
                relative = source.relative_to(self.root).as_posix()
                text = source.read_text()
                spans = None
                for match in INCLUDE.finditer(text):
                    folder = path if match[1] else posixpath.dirname(relative)
                    file = match[2].lstrip("/") if match[1] else match[2]
                    included = posixpath.normpath(posixpath.join(folder, file))
                    is_nightly = relative.startswith(CORE_YAML_BINS)
                    is_release = False
                    if not is_nightly and not (
                        test_path(relative) or test_path(included)
                        or included in {"README.md", "docs/api/node/add.mdx"}
                    ):
                        if spans is None:
                            spans = inline_test_spans(text)
                        is_release = not any(start <= match.start() < end for start, end in spans)
                    entries.append((included, name, is_nightly, is_release))
        self._cached_include_entries = entries
        return entries

    def includes(self, changed):
        tests, release, nightly = set(), set(), False
        if not changed:
            return tests, release, nightly
        for included, name, is_nightly, is_release in self._include_entries():
            if included not in changed:
                continue
            if is_nightly:
                nightly = True  # read only by a Core YAML binary
            else:
                tests.add(name)
                if is_release:
                    release.add(name)
        return tests, release, nightly


def closure(seeds, graph):
    seen = set(seeds)
    queue = deque(seeds)
    while queue:
        for dependent in graph.get(queue.popleft(), ()):
            if dependent not in seen:
                seen.add(dependent)
                queue.append(dependent)
    return seen


def rust_shards(packages, doctests, nightly):
    """Partition affected Orbit Rust tests into balanced hosted shards.

    - `hub-1`..`hub-<HUB_SHARDS>`: `orbit-hub` alone, split by nextest's slice partition
      while sharing one `ci-dev-hub` cache (only `hub-1` saves).
    - `agent`: agent/node/firewall/power/incus crates, compiles no Hub.
    - `ext`: extension crates (`orbit-ext-tasks`, etc.), compiles no `orbit-hub-core` tests.
    - `crates`: every remaining workspace crate plus `core_yaml_nightly`.
    """
    pkg_set = set(packages)
    doc_set = set(doctests)
    shards = []
    if "orbit-hub" in pkg_set:
        gw_docs = "orbit-hub" if "orbit-hub" in doc_set else ""
        for idx in range(1, HUB_SHARDS + 1):
            shards.append({
                "id": f"hub-{idx}",
                "packages": "orbit-hub",
                "doctests": gw_docs if idx == 1 else "",
                "partition": f"slice:{idx}/{HUB_SHARDS}",
                "nightly": False,
                "cache_key": "hub",
                "save_cache": idx == 1,
            })
    agent_pkgs = [p for p in packages if p in AGENT_SHARD_PACKAGES]
    if agent_pkgs:
        agent_docs = [p for p in doctests if p in AGENT_SHARD_PACKAGES]
        shards.append({
            "id": "agent",
            "packages": " ".join(agent_pkgs),
            "doctests": " ".join(agent_docs),
            "partition": "",
            "nightly": False,
            "cache_key": "agent",
            "save_cache": True,
        })
    ext_pkgs = [p for p in packages if p in EXT_SHARD_PACKAGES]
    if ext_pkgs:
        ext_docs = [p for p in doctests if p in EXT_SHARD_PACKAGES]
        shards.append({
            "id": "ext",
            "packages": " ".join(ext_pkgs),
            "doctests": " ".join(ext_docs),
            "partition": "",
            "nightly": False,
            "cache_key": "ext",
            "save_cache": True,
        })
    excluded = AGENT_SHARD_PACKAGES | EXT_SHARD_PACKAGES | {"orbit-hub"}
    crate_pkgs = [p for p in packages if p not in excluded]
    if crate_pkgs or nightly:
        crate_docs = [p for p in doctests if p not in excluded]
        shards.append({
            "id": "crates",
            "packages": " ".join(crate_pkgs),
            "doctests": " ".join(crate_docs),
            "partition": "",
            "nightly": bool(nightly),
            "cache_key": "crates",
            "save_cache": True,
        })
    return shards


def nats_shards(packages):
    """Partition affected live NATS packages into 1-3 balanced shards (`core`, `agent-bin`, `hub-bin`)."""
    nats_pkgs = [p for p in packages if p in NATS_PACKAGES]
    core_pkgs = [p for p in nats_pkgs if p in NATS_CORE_PACKAGES]
    bin_pkgs = [p for p in nats_pkgs if p not in NATS_CORE_PACKAGES]
    shards = []
    if core_pkgs:
        shards.append({"id": "core", "packages": " ".join(core_pkgs)})
    if "orbit-agent" in bin_pkgs:
        shards.append({"id": "agent-bin", "packages": "orbit-agent"})
    if "orbit-hub" in bin_pkgs:
        shards.append({"id": "hub-bin", "packages": "orbit-hub"})
    other_bins = [p for p in bin_pkgs if p not in ("orbit-agent", "orbit-hub")]
    if other_bins:
        shards.append({"id": "bins", "packages": " ".join(other_bins)})
    return shards


@dataclass
class Plan:
    packages: list[str]
    doctests: list[str]
    releases: list[str]
    docs: bool
    proof: bool
    nightly: bool = False  # the Core YAML nightly updater's feature-enabled clippy and tests
    direct: list[str] = field(default_factory=list)  # packages that own or read a changed path, for attribution
    # Packages the change reaches only because their tests run against a server that uses no NATS (NO_NATS). They test
    # again, and their live NATS tests have nothing new to show.
    nats_free: list[str] = field(default_factory=list)

    def outputs(self):
        nats = [p for p in self.packages if p in NATS_PACKAGES and p not in self.nats_free]
        return {
            "rust": bool(self.packages),
            "packages": " ".join(self.packages),
            "rust_shards": json.dumps(rust_shards(self.packages, self.doctests, self.nightly), separators=(",", ":")),
            "nats_packages": " ".join(nats),
            "nats_shards": json.dumps(nats_shards(nats), separators=(",", ":")),
            "macos_agent": RELEASE_PACKAGES["orbit-agent"] in self.packages,
            "doctests": " ".join(self.doctests),
            "releases": json.dumps(self.releases, separators=(",", ":")),
            "hub_changed": "orbit-hub" in self.releases,
            "agent_changed": "orbit-agent" in self.releases,
            "dns_changed": "orbit-dns" in self.releases,
            "bus_changed": "orbit-bus" in self.releases,
            "docs": self.docs,
            "proof": self.proof,
            "core_yaml_nightly": self.nightly,
        }


def plan(current, base, changed, full=False, *, releases_only=False):
    """Orbit's root workspace. `full` runs every Orbit check without forcing a release."""
    sources, release, nightly = current.includes(changed)
    # Core YAML binary sources: their checks only, never orbit-core-yaml's dependents or releases.
    nightly |= any(p.startswith(CORE_YAML_BINS) for p in changed)
    changed = {p for p in changed if not p.startswith(CORE_YAML_BINS)}
    # The contracts workspace's prose (README, each crate's PROVENANCE.md) is read by no build or
    # test. orbit-hub-shared-operations is a root member, so without this its provenance would test
    # and release the Hub.
    prose = {p for p in changed if any(surfaces.match(p, glob) for glob in surfaces.CONTRACTS_INERT)}
    changed = changed - prose
    if "docs/openapi.json" in changed:
        # The Hub embeds and serves docs/openapi.json, and build.rs reads it to generate the
        # inputs checked by mcp_tests.rs. The fixtures in contracts/ reach Orbit only through
        # test includes (above); the checker scripts and the contracts workspace not at all.
        hub = RELEASE_PACKAGES["orbit-hub"]
        sources.add(hub)
        release.add(hub)
    if changed & DARWIN_AGENT_PACKAGING:
        release.add(RELEASE_PACKAGES["orbit-agent"])
    if changed & CONFIG:
        release.update(current.paths)

    if base:
        old_root = read_toml(base.root / "Cargo.toml")
        new_root = read_toml(current.root / "Cargo.toml")
        if root_release_config(old_root) != root_release_config(new_root):
            release.update(current.paths)
        for package in RELEASE_PACKAGES.values():
            # The member loop below handles new packages.
            if package not in base.paths or package not in current.paths:
                continue
            if current.release_inputs(package) != base.release_inputs(package):
                release.add(package)

    for name, folder in current.paths.items():
        paths = {p.removeprefix(folder + "/") for p in changed if p.startswith(folder + "/")}
        if paths:
            sources.add(name)
        if any(p != "Cargo.toml" and not test_path(p) for p in paths):
            release.add(name)
        if base:
            old_folder = base.paths.get(name)
            if old_folder is None or (
                release_manifest(read_toml(base.root / old_folder / "Cargo.toml"))
                != release_manifest(read_toml(current.root / folder / "Cargo.toml"))
                or base.declarations(name) != current.declarations(name)
            ):
                release.add(name)

    release = closure(release, current.normal)
    binaries = [token for token, package in RELEASE_PACKAGES.items() if package in release]
    if releases_only:
        return binaries

    direct = set(sources)
    all_tests = bool(changed & (CONFIG | TEST_CONFIG | {"Cargo.toml", "Cargo.lock"}))
    all_tests |= full or any(
        p.startswith("tools/ci-plan/") and not PurePosixPath(p).name.startswith("test_")
        for p in changed
    )
    if any(p.startswith(NODE_FILES) and not p.endswith(".md") for p in changed):
        sources.add(RELEASE_PACKAGES["orbit-agent"])
    if all_tests:
        sources.update(current.paths)
    affected = closure(sources, current.normal)
    tests = affected | {dependent for p in affected for dependent in current.dev[p]}
    reads_nats = affected | {dependent for p in affected - NO_NATS for dependent in current.dev[p]}
    proof = any(path.startswith("dev/fanout/") for path in changed)
    if proof:
        tests.add(PROOF)
    else:
        tests.discard(PROOF)
    # The Orbit docs job rebuilds the shared renderer, checks both sites' copies and exercises both
    # chart corpora and both site adapters. Its chart check reads the charts proofs/run.ts names.
    docs = any(p.startswith(("docs/", "tools/sequence-diagram/")) or p == "proofs/run.ts"
               or surfaces.conn_renderer_input(p) for p in changed)
    return Plan(sorted(tests), sorted(tests & current.doctests),
                binaries,
                full or docs or ".github/workflows/ci.yml" in changed,
                proof, nightly or CORE_YAML in tests, sorted(direct), sorted(tests - reads_nats))


def with_base(root, base, changed, full=False, *, releases_only=False):
    current = metadata(root)
    if not any(path == "Cargo.lock" or path.endswith("Cargo.toml") for path in changed):
        return plan(current, None, changed, full, releases_only=releases_only)
    with tempfile.TemporaryDirectory() as folder:
        # Keep the checkout and its index intact while resolving the old lockfile.
        with tempfile.TemporaryFile() as archive:
            subprocess.run(["git", "archive", base], cwd=root, stdout=archive, check=True)
            archive.seek(0)
            with tarfile.open(fileobj=archive) as tar:
                tar.extractall(folder, filter="data")
        return plan(current, metadata(Path(folder).resolve()), changed, full,
                    releases_only=releases_only)


def changed_paths(root, base):
    # Turning off rename detection gives both endpoints, including deleted paths.
    names = run("git", "diff", "--no-renames", "--name-only", "-z", base, "HEAD", "--", cwd=root)
    return set(names.decode().split("\0")) - {""}


def orbit_jobs(result):
    outputs = result.outputs()
    rust = outputs["rust"] or outputs["core_yaml_nightly"]
    return {job for job, run in (
        ("rust", rust), ("rust-clippy", rust), ("nats", bool(outputs["nats_packages"])),
        ("macos-agent", outputs["macos_agent"]), ("docs", outputs["docs"]),
    ) if run}


def outputs(orbit, selection):
    """Everything the CI workflow reads. `selected` is the only list of check jobs that run."""
    selected = sorted(orbit_jobs(orbit) | selection.jobs() | {"lint"})
    assert set(selected) <= set(surfaces.CHECK_JOBS), selected
    result = {
        **orbit.outputs(),
        **selection.conn_jobs(),
        "selected": json.dumps(selected, separators=(",", ":")),
        # `releases` says what a main push would build; this reviewed switch says whether it may.
        "publish": publishing.enabled("builds-main"),
        "full": bool(selection.full),
        "clean": selection.clean,
    }
    # A tree proof names this digest: a push reuses only a proof of the same selection.
    canonical = json.dumps(result, sort_keys=True, separators=(",", ":")).encode()
    result["plan_digest"] = hashlib.sha256(canonical).hexdigest()[:16]
    # Static build metadata does not change the check selection or its tree proof.
    result["release_packages"] = json.dumps(RELEASE_PACKAGES, separators=(",", ":"))
    return result


def plan_all(root):
    """A push without a base: every check, cold, every release."""
    current = metadata(root)
    orbit = Plan(sorted(current.paths), sorted(current.doctests), list(BINARIES), True, True, True)
    return orbit, surfaces.everything(root, "no base to compare with", clean=True)


def plan_paths(root, changed, base=None):
    selection = surfaces.select(changed, root)
    orbit_paths = selection.orbit_paths
    full = bool(selection.full)
    if base is None:
        orbit = plan(metadata(root), None, orbit_paths, full)
    else:
        orbit = with_base(root, base, orbit_paths, full)
    return orbit, selection


def scope_identity(root):
    """What the scope was computed for: this run attempt and the merge commit it checked out."""
    merge, base, head = run("git", "rev-list", "--parents", "-n", "1", "HEAD", cwd=root).decode().split()
    if head != os.environ["PULL_REQUEST_HEAD"]:
        raise SystemExit("the checkout does not merge the pull request's head")
    repository = os.environ["GITHUB_REPOSITORY"]
    return {
        "repository": repository,
        "workflow": os.environ["GITHUB_WORKFLOW_REF"].partition("@")[0].removeprefix(f"{repository}/"),
        "run": int(os.environ["GITHUB_RUN_ID"]),
        "attempt": int(os.environ["GITHUB_RUN_ATTEMPT"]),
        "pull_request": int(os.environ["PULL_REQUEST"]),
        "base": base,
        "head": head,
        "merge": merge,
        "tree": run("git", "rev-parse", "HEAD^{tree}", cwd=root).decode().strip(),
    }


def write_scope(root, file):
    """Publishes what the pull request's whole diff can break. A diff only: `--paths` is a narrowed local selection."""
    identity = scope_identity(root)
    changed = changed_paths(root, identity["base"])
    precise = changed - surfaces.planner_inputs(changed)
    graphs = surfaces.load_graphs(root)
    selection = surfaces.select(precise, root, graphs)
    orbit = with_base(root, identity["base"], selection.orbit_paths)
    known = set(metadata(root).paths)
    text = json.dumps(surfaces.attribution_scope(
        identity, root, changed, graphs, selection, orbit_known=known,
        orbit_direct=set(orbit.direct), orbit_affected=set(orbit.packages)), separators=(",", ":"))
    if len(text) > surfaces.SCOPE_BYTES:
        raise SystemExit("the attribution scope is too large to publish")
    Path(file).write_text(text)


def release_paths(root, paths):
    """Project surfaces.select onto orbit_paths without loading Conn test graphs."""
    paths = paths - {""}
    large = len(paths) > surfaces.LARGE_DIFF
    if not large:
        paths = {p for p in paths if not (
            p.startswith(surfaces.TRUSTED_TEST_PREFIXES) and p.endswith(".py")
            and p not in surfaces.SCOPED_WORKFLOWS
        )}
    return {p for p in paths if not surfaces.under(p, "conn")
            or p in surfaces.orbit_included_by(root)
            or (not large and surfaces.conn_renderer_input(p))}


def releases_only(root, paths, base=None):
    changed = release_paths(root, paths)
    # No Orbit paths means no includes, manifest comparisons or release seeds.
    # Even prose outside Conn can be embedded by a member, so keep it in plan().
    if not changed:
        return []
    if base is None:
        return plan(metadata(root), None, changed, releases_only=True)
    return with_base(root, base, changed, releases_only=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("base", nargs="?",
                        help="commit to diff against HEAD, or 'all' for a push without a base")
    parser.add_argument("--base", dest="base_option", help="same as the positional base")
    parser.add_argument(RELEASES_ONLY_FLAG, action="store_true", help="print only the releases output")
    parser.add_argument("--paths", nargs="+", help="plan these paths instead of a diff (local use)")
    parser.add_argument("--scope", metavar="FILE",
                        help="write the checked-out pull request's failure attribution scope and print nothing")
    parser.add_argument("--explain", action="store_true", help="also print why to stderr")
    args = parser.parse_args()
    if args.base_option is not None:
        if args.base is not None:
            parser.error("give the base only once")
        args.base = args.base_option
    root = Path(run("git", "rev-parse", "--show-toplevel").decode().strip()).resolve()
    if args.scope:
        if args.base or args.paths or args.releases_only:
            parser.error("--scope reads the whole pull request diff and takes no selection")
        write_scope(root, args.scope)
        return
    if args.releases_only:
        publishing.enabled("builds-main")  # Validate the same trusted switch as outputs().
        if args.paths:
            releases = releases_only(root, set(args.paths))
        elif args.base == "all":
            releases = list(BINARIES)
        elif args.base:
            releases = releases_only(root, changed_paths(root, args.base), args.base)
        else:
            parser.error("give a base commit, 'all', or --paths")
        print("releases=" + json.dumps(releases, separators=(",", ":")))
        return
    if args.paths:
        orbit, selection = plan_paths(root, set(args.paths))
    elif args.base == "all":
        orbit, selection = plan_all(root)
    elif args.base:
        orbit, selection = plan_paths(root, changed_paths(root, args.base), args.base)
    else:
        parser.error("give a base commit, 'all', or --paths")
    if args.explain:
        for line in selection.full:
            print(f"full: {line}", file=sys.stderr)
        for path in selection.unknown:
            print(f"conservative: {path}", file=sys.stderr)
        if selection.ios:
            print("conn-ios: bindings and DesignKit-free Swift only; the full app needs the "
                  "maintainer's Mac with DesignKit", file=sys.stderr)
    for name, value in outputs(orbit, selection).items():
        print(f"{name}={json.dumps(value) if isinstance(value, bool) else value}")


if __name__ == "__main__":
    main()
