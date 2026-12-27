"""Which shipped artifacts a change would rebuild: a dry-run target beside today's release controls.

    python3 tools/ci-plan/release_selection.py [--base <commit>] [--generated-unchanged] <path>...

`select()` answers, for a list of changed paths, three separate things:

- `current_releases`: what a main push would build and publish today: plan.py's Orbit binaries
  (ci.yml), unchanged, and the Linux Conn Server when `conn_server_linux` selects it
  (conn-server-linux.yml, while builds-main is on). Versioned Conn Server releases stay tag-gated
  (conn-server-release.yml) and Conn's clients have none.
- `artifacts`: the dry-run target. Each shipped artifact (COMPONENTS) whose bytes the change can
  reach through its real build: today's planner for Orbit's binaries, the resolved Cargo graphs
  surfaces.py loads for Conn (normal and build edges, production targets and resolved features),
  the files the packaging scripts copy, and the release jobs of the workflows that build them.
- `manifest_simulation`: the same target if crates/core-yaml/core.yaml were fed to the Hub
  and the agents as a manifest instead of being compiled into them (`include_str!` today). Only the
  recipe's own cause is removed: Orbit's part is plan.py rerun on the diff without core.yaml (and
  without the feature-gated files the target excludes), so a manifest, lockfile or other base
  comparison that no single path carries still rebuilds what it rebuilds.

A path this module cannot place is an `uncertainties` entry: the selection failed and its
artifacts must not be trusted. Nothing here builds, writes or publishes; it reads the tree,
`cargo metadata --locked` and, given a base, `git show`/`git archive` of that base.
"""

from __future__ import annotations

import argparse
from collections import defaultdict
import json
from pathlib import Path, PurePosixPath
import posixpath
import re
import subprocess
import sys
import tarfile
import tempfile
import tomllib

import plan
import publishing
import surfaces

HUB = "hub-linux-x86_64"
AGENT_LINUX = "agent-linux-x86_64"
AGENT_DARWIN = "agent-darwin-arm64"
DNS_LINUX = "dns-linux-x86_64"
BUS_LINUX = "bus-linux-x86_64"
CONN_SERVER_LINUX = "conn-server-linux-x86_64"
CONN_SERVER_DARWIN = "conn-server-darwin-arm64"
CONN_MACOS = "conn-darwin-arm64"
CONN_IOS = "commander-ios-arm64"
REMOTE_CONTROL = "remote-control-darwin-arm64"
ORBIT_MACOS = "orbit-darwin-arm64"

# Every shipped artifact, by stable ID. Hub is the Orbit Hub, DNS the standalone private DNS
# server (orbit-dns, Linux only), bus the message bus (orbit-bus, Linux only), and Orbit the macOS menu-bar app (Orbit.app). The others are
# named after Orbit Agent, Conn Server and Conn (GPUI). Conn for iPhone still carries the older component name,
# commander: the Hub's stored iOS pipeline finds its artifact by that prefix.
COMPONENTS = {
    HUB: {"component": "hub", "platform": "linux-x86_64"},
    AGENT_LINUX: {"component": "agent", "platform": "linux-x86_64"},
    AGENT_DARWIN: {"component": "agent", "platform": "darwin-arm64"},
    DNS_LINUX: {"component": "dns", "platform": "linux-x86_64"},
    BUS_LINUX: {"component": "bus", "platform": "linux-x86_64"},
    CONN_SERVER_LINUX: {"component": "conn-server", "platform": "linux-x86_64"},
    CONN_SERVER_DARWIN: {"component": "conn-server", "platform": "darwin-arm64"},
    CONN_MACOS: {"component": "conn", "platform": "darwin-arm64"},
    CONN_IOS: {"component": "commander", "platform": "ios-arm64"},
    REMOTE_CONTROL: {"component": "remote-control", "platform": "darwin-arm64"},
    ORBIT_MACOS: {"component": "orbit", "platform": "darwin-arm64"},
}

# The other spelling of each renamed artifact: the older one where the ID above is new, and the coming
# one where it is not.
OTHER_IDS = {
    AGENT_DARWIN: "technician-darwin-arm64",
    CONN_SERVER_DARWIN: "station-darwin-arm64",
    CONN_MACOS: "commander-darwin-arm64",
    AGENT_LINUX: "technician-linux-x86_64",
    CONN_SERVER_LINUX: "station-linux-x86_64",
    CONN_IOS: "conn-ios-arm64",
}
_LOGICAL_IDS = {other: name for name, other in OTHER_IDS.items()}


def logical_artifact(name):
    """The ID in COMPONENTS of an artifact named in either spelling."""
    return _LOGICAL_IDS.get(name, name)


CONN_SERVERS = (CONN_SERVER_LINUX, CONN_SERVER_DARWIN)
LINUX_SERVER_WORKFLOW = ".github/workflows/conn-server-linux.yml"
LINUX_SERVER_BUILD = ".github/workflows/conn-server-linux-build.yml"
# The names a diff from a commit before the rename still carries.
PACKAGING_ALIASES = {
    ".github/workflows/station-linux.yml": LINUX_SERVER_WORKFLOW,
    ".github/workflows/station-linux-build.yml": LINUX_SERVER_BUILD,
}

# plan.BINARIES -> artifacts. ci.yml builds orbit-agent for Linux (release-binaries) and macOS
# (release-agent-darwin) from the same `agent_changed`, so both follow the agent. orbit-dns and
# orbit-bus build for Linux only (release-binaries, `dns_changed` and `bus_changed`).
BINARY_ARTIFACTS = {
    "orbit-hub": (HUB,),
    "orbit-agent": (AGENT_LINUX, AGENT_DARWIN),
    "orbit-dns": (DNS_LINUX,),
    "orbit-bus": (BUS_LINUX,),
}
assert set(BINARY_ARTIFACTS) == set(plan.BINARIES)

# Conn packages whose binary or library ships, by folder: the roots the Cargo graph is walked to.
# conn-server: release-tarball.mjs. conn-app, conn-browser-panel and conn-database (its
# conn-database-helper bin): bundle-app.sh. conn-ffi: build-core.sh's ConnCore.xcframework.
CONN_PRODUCTS = {
    "conn/apps/server/crates/conn-server": CONN_SERVERS,
    "conn/apps/gpui/crates/conn-app": (CONN_MACOS,),
    "conn/crates/conn-browser-panel": (CONN_MACOS,),
    "conn/crates/conn-database": (CONN_MACOS,),
    "conn/crates/conn-ffi": (CONN_IOS,),
}

SERVER = "conn/apps/server"
TARBALL = f"{SERVER}/tools/release-tarball.mjs"
MACOS_APP = f"{SERVER}/tools/macos-app.sh"
SDK_HOST = f"{SERVER}/helpers/sdk-host"
GPUI = "conn/apps/gpui"
IOS = "conn/apps/ios"
# Files the packaging scripts copy into, or run to make, a shipped artifact.
PACKAGING = {
    TARBALL: (CONN_SERVERS, "builds and packs the Conn Server release folder"),
    f"{SERVER}/tools/sealed-env.mjs": (CONN_SERVERS, "the build environment release-tarball.mjs runs cargo and npm in"),
    f"{SERVER}/crates/conn-preview/chrome.json": (CONN_SERVERS, "copied into the release folder by release-tarball.mjs"),
    f"{SERVER}/tools/release/release.mjs": (CONN_SERVERS, "names and manifests the release files"),
    f"{SERVER}/tools/release/release-lib.mjs": (CONN_SERVERS, "names and manifests the release files"),
    MACOS_APP: ((CONN_SERVER_DARWIN,), "wraps the macOS folder in Conn Server.app"),
    f"{SERVER}/tools/release/sign-macos.sh": ((CONN_SERVER_DARWIN,), "signs Conn Server.app"),
    f"{GPUI}/icons/Conn.icns": ((CONN_MACOS, CONN_SERVER_DARWIN),
                                "copied into Conn.app (bundle-app.sh) and Conn Server.app (macos-app.sh)"),
    f"{GPUI}/scripts/bundle-app.sh": ((CONN_MACOS,), "assembles Conn.app"),
    f"{IOS}/project.yml": ((CONN_IOS,), "the iPhone app's XcodeGen spec"),
    f"{IOS}/scripts/build-core.sh": ((CONN_IOS,), "builds ConnCore.xcframework from conn-ffi"),
    f"{IOS}/scripts/ios-bindings.sh": ((CONN_IOS,), "generates the committed Swift bindings"),
    **{path: ((CONN_SERVER_LINUX,), why) for path, why in (
        (LINUX_SERVER_WORKFLOW, "builds, publishes and verifies the Linux Conn Server on main"),
        (LINUX_SERVER_BUILD, "the Linux Conn Server build and archive checks that main runs"),
        (f"{SERVER}/tools/release/conn-server-verify.sh",
         "verifies the Linux Conn Server archive before and after upload"),
    )},
}
PACKAGING_TREES = {
    f"{IOS}/Conn/": ((CONN_IOS,), "iPhone app source or resource"),
    f"{IOS}/ConnCore/Generated/": ((CONN_IOS,), "generated Swift bindings compiled into the app"),
    f"{IOS}/Conn.xcodeproj/": ((CONN_IOS,), "the iPhone app's Xcode project"),
}
# The release workflows' build jobs (and everything above `jobs:`, such as `env:`).
RELEASE_WORKFLOWS = {
    ".github/workflows/ci.yml": {
        "release-binaries": (HUB, AGENT_LINUX, DNS_LINUX), "release-agent-darwin": (AGENT_DARWIN,)},
    ".github/workflows/conn-server-release.yml": {"linux": (CONN_SERVER_LINUX,), "macos": (CONN_SERVER_DARWIN,)},
    ".github/workflows/apple-signing-inputs.yml": {
        "build-conn-server": (CONN_SERVER_DARWIN,),
        "build-conn": (CONN_MACOS,),
        "build-remote-control": (REMOTE_CONTROL,),
        "build-orbit": (ORBIT_MACOS,),
    },
}
# The exporter that writes docs/openapi.json: in no product's Cargo graph.
EXPORTER = "contracts/hub-openapi/"
EXPORTED = "docs/openapi.json"
CORE_YAML = "crates/core-yaml/core.yaml"
# Build configuration Cargo reads for every package below its folder.
BUILD_CONFIG = ("rust-toolchain.toml", "rust-toolchain", ".cargo/")
# Read by no build: lint and format configuration.
LINT_CONFIG = {"clippy.toml", ".clippy.toml", "rustfmt.toml", ".rustfmt.toml", "deny.toml"}
# Conn paths that ship in nothing, with why. Anything unlisted that no rule places is uncertain.
CONN_NONE = (
    (("conn/docs/**",), "Conn's docs site"),
    (("conn/tools/panel-starter/**",), "panel template tool, not shipped"),
    ((f"{SERVER}/tools/**",), "Conn Server development, check or release-verification tool"),
    ((f"{GPUI}/scripts/chromium-pin.json",),
     "independent Chromium runtime pin (separate GitHub release asset; not packed into Conn.app)"),
    ((f"{GPUI}/scripts/**",), "Conn Desktop development script, not run by bundle-app.sh"),
    ((f"{GPUI}/lints/**", f"{SERVER}/lints/**"), "lint configuration"),
    ((f"{GPUI}/references.pin",), "reference checkout pin, read by sync-refs.sh only"),
    ((f"{GPUI}/icons/**",), "icon source; only Conn.icns is copied into an app"),
    ((f"{GPUI}/panels/**",), "hosted web panel source; Orbit serves it and Conn.app ships no panel"),
    ((f"{IOS}/ConnTests/**", f"{IOS}/ConnUITests/**"), "iPhone app tests"),
    ((f"{IOS}/scripts/**",), "iPhone check or QA script"),
    ((f"{SDK_HOST}/**",), "SDK host file release-tarball.mjs does not copy"),
)
SIMULATION_NOTE = ("Simulated: crates/core-yaml/core.yaml fed to the Hub and the agents as a manifest "
                   "instead of include_str! into orbit-core-yaml. Its edits then change recipes, not binaries; "
                   "every other input keeps its real build.")
PER_PATH_LIMIT = 400  # past this, Orbit releases are attributed to the whole diff (plan.py is per call)
CFG_FEATURE_MOD = re.compile(
    r'#\[cfg\(feature\s*=\s*"([^"]+)"\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;')
# rust-embed's `#[derive(RustEmbed)]` (or `Embed`) attributes: a folder, relative to CARGO_MANIFEST_DIR,
# whose files the package's binary carries although no Rust source names them, and its glob filters.
EMBED_ATTR = re.compile(r'#\[\s*(folder|include|exclude)\s*=\s*"([^"\\]*)"\s*\]')
EMBED_FILTER = re.compile(r"#\[\s*(include|exclude)\b")
EMBED_GREP = r"#\[[[:space:]]*folder[[:space:]]*="
# rust-embed (8.x) applies `#[include]`/`#[exclude]` only with its `include-exclude` feature; without it,
# rust-embed-utils' PathMatcher takes every file of the folder.
EMBED_CRATE, EMBED_FILTER_FEATURE = "rust-embed", "include-exclude"
# The Rust targets each Conn artifact is compiled for (release-tarball.mjs, bundle-app.sh on an arm64
# Mac, build-core.sh's ConnCore.xcframework), with the cfg values Cargo evaluates dependencies against.
_APPLE = {"target_family": {"unix"}, "unix": True, "windows": False, "target_vendor": {"apple"},
          "target_env": {""}, "target_pointer_width": {"64"}, "target_endian": {"little"}}
_DARWIN = ("aarch64-apple-darwin", {**_APPLE, "target_os": {"macos"}, "target_arch": {"aarch64"}, "target_abi": {""}})
RUST_TARGETS = {
    CONN_SERVER_LINUX: (("x86_64-unknown-linux-musl", {
        "target_family": {"unix"}, "unix": True, "windows": False, "target_vendor": {"unknown"},
        "target_env": {"musl"}, "target_pointer_width": {"64"}, "target_endian": {"little"},
        "target_os": {"linux"}, "target_arch": {"x86_64"}, "target_abi": {""}}),),
    CONN_SERVER_DARWIN: (_DARWIN,),
    CONN_MACOS: (_DARWIN,),
    CONN_IOS: (("aarch64-apple-ios", {**_APPLE, "target_os": {"ios"}, "target_arch": {"aarch64"},
                                           "target_abi": {""}}),
                    ("aarch64-apple-ios-sim", {**_APPLE, "target_os": {"ios"}, "target_arch": {"aarch64"},
                                               "target_abi": {"sim"}})),
}
# Licence, notice and provenance texts. They ship only when a real mechanism carries them: a production
# include, a RustEmbed folder whose filters take them, a build script that names them or a packaging
# script that copies them. Their name never selects anything on its own.
LEGAL_NAME = re.compile(r"^(LICEN[CS]E|COPYING|NOTICE|AUTHORS|PROVENANCE|OFL)([._-].*)?$", re.I)
# What a build script would have to contain to read a file it does not name.
BUILD_LISTS = re.compile(r"\bread_dir\b|\bWalkDir\b|\bwalkdir::|\bglob(walk)?::|\bfs_extra\b|\binclude!\s*\("
                         r"|^\s*(pub(\([^)]*\))?\s+)?mod\s+\w+\s*;|#\[path\s*=", re.M)
DOC_NAME = re.compile(r"^(README|CHANGELOG|CONTRACT|PROTOCOL|SOURCES|DROP-IN)([._-].*)?$", re.I)
# Files of a Conn package outside every production target that ship in nothing, with why. Any other
# such file is uncertain: a new mechanism (an embed, a packaging copy) could read it.
PACKAGE_NONE = (
    ((f"{SERVER}/crates/*/tools/**",), "package development, conformance or capture tool; no target, "
                                       "build script, embed or packaging script reads it"),
    ((f"{GPUI}/crates/conn-panel-browser/run-overlay-browser-tests.sh",), "overlay browser test runner"),
    ((f"{SERVER}/crates/conn-contract/generated/report.json",), "generator report bump-report.mjs reads"),
    ((f"{SERVER}/crates/conn-mcp/tools.implemented",), "tool list a conn-mcp test checks"),
    ((f"{SERVER}/crates/conn-hub-api/operations.txt",),
     "input of the gen binary (behind its feature); the generated src/ is checked in"),
)


def run(*args, cwd):
    return subprocess.run(args, cwd=cwd, check=True, capture_output=True).stdout


def match(path, pattern):
    return surfaces.match(path, pattern)


# ---------------------------------------------------------------- the Conn graphs


class ConnGraph:
    """surfaces.Graphs over Conn's workspaces, plus what a release needs: each path package's
    production targets and resolved features."""

    def __init__(self, root, documents):
        self.root = root
        self.documents = documents
        self.graphs = surfaces.Graphs(documents, root)
        self.targets = {}  # folder -> [(kind, src_path, required_features)]
        self.features = defaultdict(set)  # folder -> features some resolve enables
        self.names = {}
        for data in documents.values():
            packages = {p["id"]: p for p in data["packages"]}
            for package in packages.values():
                if package.get("source") is None:
                    folder = self.folder(package["manifest_path"])
                    self.names[folder] = package["name"]
                    self.targets[folder] = [
                        (kinds, self.folder(t["src_path"], parent=False), tuple(t.get("required-features", ())))
                        for t in package["targets"] for kinds in [set(t["kind"])]]
            for node in data["resolve"]["nodes"]:
                if packages[node["id"]].get("source") is None:
                    self.features[self.folder(packages[node["id"]]["manifest_path"])] |= set(node["features"])

    def folder(self, path, parent=True):
        path = Path(path).resolve()
        return (path.parent if parent else path).relative_to(self.root).as_posix()

    def package_of(self, path):
        best = None
        for key in self.graphs.packages:
            found = self.graphs.package_of(key, path)
            if found is not None and (best is None or len(found) > len(best)):
                best = found
        return best

    def workspace_of(self, folder):
        return next((ws for ws in surfaces.CONN_WORKSPACES if folder in self.graphs.members[ws.key]), None)

    def products(self, seeds):
        built = self.graphs.built(set(seeds))
        return {folder: ids for folder, ids in CONN_PRODUCTS.items() if folder in built}


def load_conn(root):
    return ConnGraph(root, surfaces.load_all_metadata(root))


def production_file(root, folder, targets, features, path):
    """Whether `path` in a package is compiled into its production targets.

    Returns (True, why) for an input, (False, why) for a file no production build compiles,
    and (None, feature) for a module only a feature that no resolved build enables compiles."""
    rel = path.removeprefix(folder + "/")
    if rel == "Cargo.toml":
        return True, "manifest"
    production = [(kinds, src, needs) for kinds, src, needs in targets
                  if kinds & {"lib", "rlib", "proc-macro", "cdylib", "staticlib", "bin", "custom-build"}
                  and set(needs) <= features]
    gated = [(kinds, src, needs) for kinds, src, needs in targets if not set(needs) <= features]
    for _, src, needs in gated:
        own = src if not src.endswith("/main.rs") else posixpath_dir(src)
        if path == src or (own != src and path.startswith(own + "/")):
            return False, f"only target {src} compiles it, behind features {list(needs)} no build enables"
    for kinds, src, _ in production:
        if "custom-build" in kinds and path == src:
            return True, "build script"
        if "custom-build" in kinds:
            continue
        base = posixpath_dir(src)
        if path.startswith(base + "/"):
            feature = gated_module(root, src, path)
            if feature is not None and feature not in features:
                return None, feature
            return True, f"compiled by target {src}"
    if any("custom-build" in kinds for kinds, _, _ in production) and not path.endswith(".md"):
        return True, "beside a build script, which may read it"
    return False, "outside every production target of the package"


def posixpath_dir(path):
    return str(PurePosixPath(path).parent)


class Embed:
    """One `#[folder = "..."]` declaration: `folder` is repository-relative, or None when the
    attribute names no fixed folder this module can resolve (an absolute path or a variable)."""

    def __init__(self, package, source, value, folder, includes, excludes, state):
        self.package, self.source, self.value, self.folder = package, source, value, folder
        self.includes, self.excludes, self.state = includes, excludes, state

    @property
    def filtered(self):
        """Whether the declaration has filters at all (None: it has some this module could not read)."""
        return None if self.includes is None else bool(self.includes or self.excludes)

    def embeds(self, path):
        """Whether rust-embed-utils' PathMatcher takes `path`, with the include-exclude feature on: not
        excluded, and included when any include is given. Globs are globset's defaults (`*` and `?` cross
        folders, case-sensitive, whole path relative to the folder). None when a glob is not understood."""
        if self.includes is None:
            return None
        rel = path.removeprefix(self.folder + "/")
        excludes = [globset_regex(glob) for glob in self.excludes]
        includes = [globset_regex(glob) for glob in self.includes]
        if None in excludes or None in includes:
            return None
        if any(glob.fullmatch(rel) for glob in excludes):
            return False
        return not includes or any(glob.fullmatch(rel) for glob in includes)


def globset_regex(glob):
    """globset 0.4's `Glob::new(glob)` (literal_separator off, backslash escapes, case-sensitive) as a
    Python regex, or None for syntax this does not model or globset rejects (nested alternates, `**`
    that is not a whole path component, an unclosed class)."""
    if any("**" in part and part != "**" for part in glob.split("/")):
        return None
    out, i, depth = [], 0, 0
    while i < len(glob):
        c = glob[i]
        if glob.startswith("**", i):
            start, end = i == 0 or glob[i - 1] == "/", i + 2 == len(glob) or glob[i + 2] == "/"
            if not (start and end) or depth:
                return None
            if i == 0 and i + 2 == len(glob):
                out.append(".*")
                i += 2
            elif i == 0:
                out.append("(?:.*/)?")
                i += 3
            elif i + 2 == len(glob):
                out[-1] = "/.*"  # `/**`: the component check put a `/` just before
                i += 2
            else:
                out[-1] = "(?:/|/.*/)"  # `/**/`: one separator or any folders between
                i += 3
            continue
        if c == "\\":
            if i + 1 == len(glob):
                return None
            out.append(re.escape(glob[i + 1]))
            i += 2
        elif c == "*":
            out.append(".*")
            i += 1
        elif c == "?":
            out.append(".")
            i += 1
        elif c == "[":
            j = i + 1
            negate = j < len(glob) and glob[j] in "!^"
            j += negate
            body_start = j
            if j < len(glob) and glob[j] == "]":
                j += 1
            while j < len(glob) and glob[j] != "]":
                j += 1
            if j >= len(glob):
                return None
            body = glob[body_start:j]
            if "\\" in body or "[" in body:
                return None
            out.append("[" + ("^" if negate else "") + "".join("\\" + ch if ch in "^]\\" else ch for ch in body) + "]")
            i = j + 1
        elif c == "{":
            if depth:
                return None
            depth += 1
            out.append("(?:")
            i += 1
        elif c == "}" and depth:
            depth -= 1
            out.append(")")
            i += 1
        elif c == "," and depth:
            out.append("|")
            i += 1
        else:
            out.append(re.escape(c))
            i += 1
    if depth:
        return None
    return re.compile("".join(out), re.S)


def cfg_holds(spec, target):
    """Whether a dependency's `target` (None, a triple, or `cfg(...)`) holds for `target` = (triple, cfg
    values): True, False, or None for a predicate this does not model (feature, panic, target_feature)."""
    if spec is None:
        return True
    triple, values = target
    if not spec.startswith("cfg("):
        return spec == triple
    tokens = re.findall(r'"[^"]*"|[A-Za-z_][A-Za-z0-9_]*|[(),=]', spec)
    pos = 0

    def take(expected=None):
        nonlocal pos
        token = tokens[pos] if pos < len(tokens) else None
        if expected is not None and token != expected:
            raise ValueError(spec)
        pos += 1
        return token

    def expr():
        name = take()
        if name in ("all", "any", "not") and pos < len(tokens) and tokens[pos] == "(":
            take("(")
            items = []
            while tokens[pos] != ")":
                items.append(expr())
                if tokens[pos] == ",":
                    take(",")
            take(")")
            if name == "not":
                if len(items) != 1:
                    raise ValueError(spec)
                return None if items[0] is None else not items[0]
            if name == "all":
                return False if False in items else None if None in items else True
            return True if True in items else None if None in items else False
        if pos < len(tokens) and tokens[pos] == "=":
            take("=")
            value = take()[1:-1]
            known = values.get(name)
            return None if not isinstance(known, set) else value in known
        known = values.get(name)
        return known if isinstance(known, bool) else None

    try:
        take("cfg")
        take("(")
        answer = expr()
        take(")")
    except (ValueError, IndexError, TypeError):
        return None
    return answer if pos == len(tokens) else None


def embed_filters_on(graph, product, target):
    """Whether rust-embed's include-exclude feature is on when `product` is built for `target`: True or
    False from the resolved graph (normal edges whose platform condition holds, and the declarations that
    request the feature), None when a condition or a feature-table request cannot be decided."""
    ws = graph.workspace_of(product)
    if ws is None:
        return None
    data = graph.documents[ws.key]
    packages = {p["id"]: p for p in data["packages"]}
    nodes = {n["id"]: n for n in data["resolve"]["nodes"]}
    start = next((pk for pk, p in packages.items() if p.get("source") is None
                  and graph.folder(p["manifest_path"]) == product), None)
    if start is None:
        return None

    def edge(dep):
        holds = [cfg_holds(k.get("target"), target) for k in dep["dep_kinds"] if k["kind"] is None]
        return True if True in holds else None if None in holds else False

    def reach(accept):
        seen, todo = {start}, [start]
        while todo:
            for dep in nodes[todo.pop()]["deps"]:
                if edge(dep) in accept and dep["pkg"] not in seen:
                    seen.add(dep["pkg"])
                    todo.append(dep["pkg"])
        return seen

    sure, maybe = reach({True}), reach({True, None})
    embeds = [pk for pk in maybe if packages[pk]["name"] == EMBED_CRATE]
    if not embeds:
        return None
    answer = False
    for embed in embeds:
        if EMBED_FILTER_FEATURE not in nodes[embed]["features"]:
            continue
        for parent in maybe:
            links = [d for d in nodes[parent]["deps"] if d["pkg"] == embed]
            if not links:
                continue
            reached = True if parent in sure else None
            link = edge(links[0])
            for decl in packages[parent]["dependencies"]:
                if decl["name"] != EMBED_CRATE or decl["kind"] is not None:
                    continue
                rename = decl.get("rename") or EMBED_CRATE
                # A request in the parent's feature table depends on which of its features this
                # platform's build enables, which the unfiltered resolve does not say: undecided.
                tabled = any(item in (f"{rename}/{EMBED_FILTER_FEATURE}", f"{rename}?/{EMBED_FILTER_FEATURE}")
                             for items in packages[parent]["features"].values() for item in items)
                asks = True if EMBED_FILTER_FEATURE in decl["features"] else None if tabled else False
                holds = cfg_holds(decl.get("target"), target)
                values = (reached, link, asks, holds)
                if all(v is True for v in values):
                    return True
                if False not in values:
                    answer = None
    return answer


def build_script_reads(root, source, path):
    """Whether the build script at `source` reads `path`: True when it names the file, None when it can
    read files it does not name (lists a folder, includes or declares other modules), else False."""
    try:
        text = (root / source).read_text(errors="replace")
    except OSError:
        return None
    name = PurePosixPath(path).name
    if name.lower() in text.lower():
        return True
    return None if BUILD_LISTS.search(text) else False


def embed_declarations(text):
    """[(offset, folder, includes, excludes)] of each `#[folder]` in a Rust source and the
    `#[include]`/`#[exclude]` attributes in its contiguous attribute block. includes and excludes are
    None when the block has a filter attribute this does not read (an escape, a raw string, a line break)."""
    lines = text.splitlines(keepends=True)
    offsets, total = [], 0
    for line in lines:
        offsets.append(total)
        total += len(line)

    def attribute(line):
        stripped = line.strip()
        return stripped.startswith(("#[", "//"))

    found = []
    for i, line in enumerate(lines):
        folder = next((m[2] for m in EMBED_ATTR.finditer(line) if m[1] == "folder"), None)
        if folder is None:
            continue
        start = i
        while start > 0 and attribute(lines[start - 1]):
            start -= 1
        end = i
        while end + 1 < len(lines) and attribute(lines[end + 1]):
            end += 1
        block = "".join(lines[start:end + 1])
        includes = [m[2] for m in EMBED_ATTR.finditer(block) if m[1] == "include"]
        excludes = [m[2] for m in EMBED_ATTR.finditer(block) if m[1] == "exclude"]
        if len(EMBED_FILTER.findall(block)) != len(includes) + len(excludes):
            includes = excludes = None
        found.append((offsets[i], folder, includes, excludes))
    return found


def embed_folders(root, graph, commit=None):
    """Every RustEmbed folder a Conn or contracts path package declares, in the working tree (tracked
    and untracked sources) or, given `commit`, at that commit (so a renamed or removed folder's old
    files are still placed). A declaration in a test or an inline test module is a test input; one in
    a module behind a feature no product build enables is gated."""
    args = ["git", "grep", "-l", "-E", EMBED_GREP, commit] if commit else \
        ["git", "grep", "--untracked", "-l", "-E", EMBED_GREP]
    listed = subprocess.run([*args, "--", "conn/*.rs", "contracts/*.rs"], cwd=root, capture_output=True,
                            text=True)
    if listed.returncode not in (0, 1):
        raise ValueError(f"git grep for RustEmbed folders failed: {listed.stderr.strip()}")
    embeds = []
    for line in listed.stdout.splitlines():
        source = line.split(":", 1)[1] if commit else line
        if any(part in surfaces.SKIP_DIRS for part in PurePosixPath(source).parts):
            continue
        text = git_show(root, commit, source) if commit else (root / source).read_text(errors="replace")
        package = graph.package_of(source)
        if text is None or package is None:
            continue
        spans = None
        for offset, value, includes, excludes in embed_declarations(text):
            if plan.test_path(source):
                state = "test"
            else:
                spans = surfaces.inline_test_spans(text) if spans is None else spans
                compiled, why = production_file(root, package, graph.targets.get(package, []),
                                                graph.features.get(package, set()), source)
                state = ("test" if any(a <= offset < b for a, b in spans) else
                         "production" if compiled else f"gated:{why}" if compiled is None else "none")
            raw = value.removeprefix("$CARGO_MANIFEST_DIR/")
            folder = None
            if raw and not raw.startswith("/") and "$" not in raw:
                folder = posixpath.normpath(posixpath.join(package, raw))
            embeds.append(Embed(package, source, value, folder, includes, excludes, state))
    return embeds


def gated_module(root, src, path):
    """The feature of `#[cfg(feature = "x")] mod name;` in a target's root that holds `path`."""
    try:
        text = (root / src).read_text()
    except OSError:
        return None
    base = posixpath_dir(src)
    for feature, name in CFG_FEATURE_MOD.findall(text):
        if path in (f"{base}/{name}.rs", f"{base}/{name}/mod.rs") or path.startswith(f"{base}/{name}/"):
            return feature
    return None


# ---------------------------------------------------------------- base comparisons


def git_show(root, base, path):
    try:
        return run("git", "show", f"{base}:{path}", cwd=root).decode()
    except subprocess.CalledProcessError:
        return None


def workflow_blocks(text):
    """{"": the text above `jobs:`, job: its block} of a workflow, by indentation."""
    blocks, current = {"": []}, ""
    in_jobs = False
    for line in text.splitlines():
        if line.startswith("jobs:"):
            in_jobs = True
            continue
        if in_jobs and re.match(r"^  [A-Za-z0-9_-]+:\s*$", line):
            current = line.strip()[:-1]
            blocks[current] = []
            continue
        if in_jobs and line and not line.startswith(" ") and not line.startswith("#"):
            in_jobs, current = False, ""
        blocks.setdefault(current, []).append(line)
    return {name: "\n".join(lines) for name, lines in blocks.items()}


def recipe_changes(root, base):
    """The core.yaml entries that differ from base: `packages.<name>` or a top-level key."""
    old = git_show(root, base, CORE_YAML)
    try:
        new = (root / CORE_YAML).read_text()
    except FileNotFoundError:
        return {"core.yaml": "removed"}
    if old is None:
        return {"core.yaml": "new file"}
    try:
        import yaml
    except ImportError:
        return {"core.yaml": "changed (PyYAML unavailable to name the entries)"}
    old, new = yaml.safe_load(old) or {}, yaml.safe_load(new) or {}
    changed = {}
    for key in sorted(set(old) | set(new)):
        if key == "packages" and isinstance(old.get(key), dict) and isinstance(new.get(key), dict):
            for name in sorted(set(old[key]) | set(new[key])):
                if old[key].get(name) != new[key].get(name):
                    changed[name] = "recipe changed" if name in old[key] and name in new[key] else \
                        ("recipe added" if name in new[key] else "recipe removed")
        elif old.get(key) != new.get(key):
            changed[key] = "top-level entry changed"
    return changed


class Base:
    """The base tree, extracted once, and its Conn workspaces' metadata on demand."""

    def __init__(self, root, commit):
        self.root, self.commit = root, commit
        self._dir = None
        self._metadata = {}

    def tree(self):
        if self._dir is None:
            self._dir = tempfile.TemporaryDirectory()
            with tempfile.TemporaryFile() as archive:
                subprocess.run(["git", "archive", self.commit], cwd=self.root, stdout=archive, check=True)
                archive.seek(0)
                with tarfile.open(fileobj=archive) as tar:
                    tar.extractall(self._dir.name, filter="data")
        return Path(self._dir.name).resolve()

    def metadata(self, ws):
        if ws.key not in self._metadata:
            folder = self.tree() / ws.dir
            self._metadata[ws.key] = (surfaces.cargo_metadata(self.tree(), ws.dir)
                                      if (folder / "Cargo.toml").exists() else None)
        return self._metadata[ws.key]

    def close(self):
        if self._dir is not None:
            self._dir.cleanup()


def release_inputs(data, root, product, lock_path):
    """What a Cargo build of `product` (a package folder) reads from its resolved graph: every
    package reached over normal and build edges with its lockfile checksum, and each path
    package's production manifest and non-dev declarations."""
    if data is None:
        return None
    packages = {p["id"]: p for p in data["packages"]}
    start = next((pk for pk, p in packages.items() if p.get("source") is None
                  and Path(p["manifest_path"]).resolve().parent == (root / product).resolve()), None)
    if start is None:
        return None
    edges = defaultdict(set)
    for node in data["resolve"]["nodes"]:
        for dep in node["deps"]:
            if any(kind["kind"] in {None, "build"} for kind in dep["dep_kinds"]):
                edges[node["id"]].add(dep["pkg"])
    features = {node["id"]: sorted(node["features"]) for node in data["resolve"]["nodes"]}
    reached = plan.closure({start}, edges)
    try:
        lock = {(p["name"], p["version"], p.get("source")): p.get("checksum")
                for p in plan.read_toml(lock_path)["package"]}
    except (OSError, KeyError):
        lock = {}
    inputs = set()
    for pk in reached:
        p = packages[pk]
        key = (p["name"], p["version"], p.get("source"))
        local = None
        if p.get("source") is None:
            manifest = plan.release_manifest(plan.read_toml(Path(p["manifest_path"])))
            manifest.get("package", {}).pop("version", None)
            local = json.dumps([manifest, [{k: v for k, v in d.items() if k != "path"}
                                           for d in p["dependencies"] if d["kind"] != "dev"]], sort_keys=True)
        inputs.add((key, lock.get(key), json.dumps(features.get(pk)), local))
    return inputs


# ---------------------------------------------------------------- selection


class Result:
    def __init__(self):
        self.artifacts = defaultdict(list)
        self.excluded = {}
        self.uncertainties = []
        self.by_path = defaultdict(set)  # path -> artifact IDs it selected (for the simulation)

    def add(self, ids, reason, path=None):
        for artifact in ids:
            assert artifact in COMPONENTS, artifact
            if reason not in self.artifacts[artifact]:
                self.artifacts[artifact].append(reason)
            if path is not None:
                self.by_path[path].add((artifact, reason))

    def uncertain(self, path, why):
        line = f"{path}: {why}"
        if line not in self.uncertainties:
            self.uncertainties.append(line)


def orbit_current(root, orbit_paths, base, full):
    """plan.py's Orbit plan, as CI runs it."""
    if base is None:
        return plan.plan(plan.metadata(root), None, orbit_paths, full)
    return plan.with_base(root, base, orbit_paths, full)


def verified_base(root, base):
    """`base` as a full commit id of this repository, or a ValueError that says why not."""
    found = subprocess.run(["git", "rev-parse", "--verify", "--quiet", f"{base}^{{commit}}"],
                           cwd=root, capture_output=True, text=True)
    if found.returncode == 0:
        return found.stdout.strip()
    shallow = subprocess.run(["git", "rev-parse", "--is-shallow-repository"], cwd=root,
                             capture_output=True, text=True).stdout.strip() == "true"
    raise ValueError(f"base {base!r} is not a commit in this repository"
                     + ("; this clone is shallow, so fetch the base commit first" if shallow else ""))


def remote_control_workspace_changed(root, base):
    """Compare only root values inherited by Remote Control's path dependencies.

    The app owns its profiles and lockfile. Changes to a member manifest are
    selected separately, so the current declarations identify the keys to compare.
    """
    old = git_show(root, base, "Cargo.toml") if base else None
    if old is None:
        return True
    before = tomllib.loads(old)["workspace"]
    after = plan.read_toml(root / "Cargo.toml")["workspace"]
    for folder in surfaces.REMOTE_CONTROL_INPUTS:
        if not folder.startswith("crates/"):
            continue  # The contracts crates belong to their own workspace.
        member = plan.read_toml(root / folder / "Cargo.toml")
        for section in ("package", "dependencies", "build-dependencies"):
            keys = "package" if section == "package" else "dependencies"
            for name, spec in member.get(section, {}).items():
                # Neither path dependency enables optional features in this build.
                if isinstance(spec, dict) and spec.get("workspace") and not spec.get("optional"):
                    if before.get(keys, {}).get(name) != after.get(keys, {}).get(name):
                        return True
    return False


def remote_control_features(root):
    """Features of local packages in the standalone app's locked Darwin graph."""
    data = json.loads(run("cargo", "metadata", "--locked", "--format-version", "1",
                          "--filter-platform", _DARWIN[0], cwd=root / surfaces.REMOTE_CONTROL))
    features = {node["id"]: set(node["features"]) for node in data["resolve"]["nodes"]}
    return {Path(package["manifest_path"]).parent: features[package["id"]]
            for package in data["packages"] if package.get("source") is None}


def _remote_control(root, paths, result, base):
    features = None
    for path in paths:
        if not surfaces.remote_control_input(path):
            continue
        if path == "Cargo.toml" and not remote_control_workspace_changed(root, base):
            continue
        folder = next((f for f in surfaces.REMOTE_CONTROL_INPUTS if path.startswith(f)), None)
        if folder:
            if "/src/bin/" in path or plan.test_path(path):
                continue
            # The root and Conn workspaces can enable different features on the
            # same library. Resolve the app once, only for a gated module.
            feature = gated_module(root, folder + "src/lib.rs", path)
            if feature is not None:
                if features is None:
                    features = remote_control_features(root)
                if feature not in features.get(root / folder, set()):
                    continue
            elif path in result.excluded:
                continue
        result.add((REMOTE_CONTROL,), f"{path}: Remote Control bundle or dependency", path)


def select(root: Path, paths: list[str], *, generated_unchanged: bool = False,
           base: str | None = None) -> dict:
    """The dry-run release selection for `paths` (repository-relative, as `git diff --name-only`).

    `generated_unchanged`: the caller proved docs/openapi.json, the exporter's only output, is
    byte-identical to what the changed exporter inputs write (CI's Hub API job exports and
    compares). `base`: the commit `paths` were diffed from; manifests, lockfiles, release
    workflows and core.yaml entries are compared with it. Without it they are uncertain."""
    root = Path(root).resolve()
    if base is not None:
        base = verified_base(root, base)
    paths = sorted({p for p in paths if p})
    result = Result()
    conn = None

    def graph():
        nonlocal conn
        if conn is None:
            conn = load_conn(root)
        return conn

    selection = surfaces.select(set(paths), root, lambda: graph().graphs)
    full = bool(selection.full)
    current = orbit_current(root, selection.orbit_paths, base, full)
    checks = json.loads(plan.outputs(current, selection)["selected"])
    current_releases = [a for binary in current.releases for a in BINARY_ARTIFACTS[binary]]
    unknown = set(selection.unknown)
    older = Base(root, base) if base else None
    try:
        orbit = _orbit(root, sorted(selection.orbit_paths), result, current, base, unknown)
        before = list(result.uncertainties)
        _conn(root, paths, result, graph, older, generated_unchanged, unknown)
    finally:
        if older is not None:
            older.close()
    _remote_control(root, paths, result, base)
    conn_server = _conn_server_verdict(result, before, selection)
    if conn_server["selected"] and publishing.enabled("builds-main"):
        current_releases.append(CONN_SERVER_LINUX)

    # The simulation removes only the recipe's own cause. Orbit's binaries are what plan.py releases for
    # the same diff without core.yaml: a cause that belongs to no single path (a manifest or lockfile
    # compared with base, or a diff past PER_PATH_LIMIT) survives it.
    recipe_in_diff = CORE_YAML in selection.orbit_paths
    simulated_releases = orbit["releases"]
    if recipe_in_diff:
        simulated_releases = set(orbit_current(
            root, set(selection.orbit_paths) - {CORE_YAML} - orbit["gated"], base, False).releases)
    whole = ("resolved release inputs or manifests differ from base (plan.py)" if base
             else "release input in this diff (plan.py)")
    simulation = defaultdict(list)
    for path, pairs in result.by_path.items():
        if path == CORE_YAML:
            continue
        for artifact, reason in pairs:
            if reason not in simulation[artifact]:
                simulation[artifact].append(reason)
    for binary in plan.BINARIES:
        if binary in simulated_releases and not orbit["attributed"].get(binary):
            # No single path other than core.yaml carries it: the whole diff (or its base comparison) does.
            for target in (result.artifacts, simulation):
                for artifact in BINARY_ARTIFACTS[binary]:
                    if f"{binary}: {whole}" not in target[artifact]:
                        target[artifact].append(f"{binary}: {whole}")
    for binary in orbit["releases"]:
        if not all(result.artifacts.get(a) for a in BINARY_ARTIFACTS[binary]):
            for artifact in BINARY_ARTIFACTS[binary]:  # never drop a release for want of a reason
                result.add((artifact,), f"{binary}: {whole}")
    for binary in plan.BINARIES:
        if binary not in simulated_releases and orbit["attributed"].get(binary):
            # A path's own plan released it but the whole diff without core.yaml does not: refuse to guess.
            result.uncertain(sorted(orbit["attributed"][binary])[0],
                             f"selects {binary} alone, but plan.py without {CORE_YAML} does not")
    recipes, simulated_uncertain = {}, []
    if CORE_YAML in paths:
        if not (root / CORE_YAML).exists():
            result.uncertain(CORE_YAML, "removed: the Hub and the agents compile it in")
        if base:
            recipes = {name: [why] for name, why in recipe_changes(root, base).items()}
            if "core.yaml" in recipes and recipes["core.yaml"][0].startswith("changed"):
                simulated_uncertain.append(f"{CORE_YAML}: {recipes['core.yaml'][0]}")
        else:
            recipes = {"core.yaml": ["changed"]}
            simulated_uncertain.append(f"{CORE_YAML}: no base, so the changed recipes are not named")

    order = list(COMPONENTS)
    return {
        "paths": paths,
        "checks": checks,
        "current_releases": [a for a in order if a in current_releases],
        "current_publish": publishing.enabled("builds-main"),
        "artifacts": {a: result.artifacts[a] for a in order if result.artifacts.get(a)},
        "excluded": dict(sorted(result.excluded.items())),
        "manifest_simulation": {
            "artifacts": {a: simulation[a] for a in order if simulation.get(a)},
            "recipes": recipes,
            "uncertainties": simulated_uncertain,
            "note": SIMULATION_NOTE,
        },
        "uncertainties": result.uncertainties,
        "conn_server_linux": conn_server,
    }


# The workflows whose Linux jobs build the Linux Conn Server (RELEASE_WORKFLOWS).
CONN_SERVER_WORKFLOWS = tuple(path for path, jobs in RELEASE_WORKFLOWS.items()
                          if any(CONN_SERVER_LINUX in ids for ids in jobs.values()))


def _conn_server_verdict(result, before, selection):
    """Whether a change selects the Linux Conn Server, and why. `before` is the uncertainty list before
    the Conn rules ran. Conservative: a cold run of every check (a CI definition or the selector
    changed, an import-sized diff, no base), an unknown path outside conn/, or any doubt the Conn
    rules or the Conn Server's release workflows raised selects it. The Conn rules place unknown Conn
    paths themselves, and a check-coverage fallback (surfaces.py running every check for a file no
    check reads) is no release input. Orbit-only doubts (Orbit.app, a crates/ path in no member)
    never reach its build."""
    reasons = list(result.artifacts.get(CONN_SERVER_LINUX, []))
    if selection.clean:
        reasons += [f"every check runs cold: {why}" for why in selection.full]
    reasons += [f"{path}: unknown path, selected conservatively" for path in sorted(selection.unknown)
                if not surfaces.under(path, "conn")]
    doubts = [line for line in result.uncertainties if line not in before]
    doubts += [line for line in before if line.startswith(tuple(f"{path}:" for path in CONN_SERVER_WORKFLOWS))]
    reasons += [f"uncertain, selected conservatively: {line}" for line in doubts]
    return {"selected": bool(reasons), "reasons": list(dict.fromkeys(reasons))}


def conn_server_linux(root: Path, paths: list[str], *, base: str | None = None, graph=None,
                  selection=None, generated_unchanged: bool = False) -> dict:
    """The Linux Conn Server part of `select()` alone: {"selected": bool, "reasons": [...]}.

    The decision conn-server-linux.yml's main push (conn_server.py select) uses. It runs only the Conn rules and the
    Conn Server's release workflows, not plan.py's per-path Orbit attribution. `graph` is a callable
    that returns a ConnGraph and `selection` a surfaces.Selection of the same paths, so a caller
    that already loaded Conn's Cargo graphs for its plan reads them once per run."""
    root = Path(root).resolve()
    if base is not None:
        base = verified_base(root, base)
    paths = sorted({p for p in paths if p})
    loaded = None

    def conn():
        nonlocal loaded
        if loaded is None:
            loaded = graph() if callable(graph) else load_conn(root)
        return loaded

    if selection is None:
        selection = surfaces.select(set(paths), root, lambda: conn().graphs)
    result = Result()
    for path in paths:
        if path in CONN_SERVER_WORKFLOWS:
            _workflow(root, path, base, result)
    before = list(result.uncertainties)
    older = Base(root, base) if base else None
    try:
        _conn(root, paths, result, conn, older, generated_unchanged, set(selection.unknown))
    finally:
        if older is not None:
            older.close()
    return _conn_server_verdict(result, before, selection)


def _orbit(root, paths, result, current, base, unknown):
    """Hub and Orbit Agent: plan.py's releases, attributed path by path.

    Returns {"releases": the binaries selected, "gated": the feature-gated paths left out of them,
    "attributed": binary -> the paths other than core.yaml whose own plan releases it}. A release no
    such path carries gets its whole-diff reason in select(), once the simulation says whether it
    survives without core.yaml."""
    workspace = plan.metadata(root)
    folders = sorted(workspace.paths.values(), key=len, reverse=True)
    orbit_paths = list(paths)
    attributed = defaultdict(set)
    releases = set()
    per_path = len(orbit_paths) <= PER_PATH_LIMIT
    for path in orbit_paths:
        if path in unknown:
            result.uncertain(path, "unknown top-level path (surfaces.ORBIT_KNOWN)")
            continue
        member = next((f for f in folders if path.startswith(f + "/")), None)
        name = PurePosixPath(path).name
        if name in ("Cargo.toml", "Cargo.lock") and (member is not None or "/" not in path):
            if base is None:
                result.uncertain(path, "manifest or lockfile: give a base to compare resolved release inputs")
                continue
        if path.startswith("crates/") and member is None:
            result.uncertain(path, "under crates/ but in no root workspace member")
            continue
        if path.startswith(surfaces.MACOS_APP):
            rel = path.removeprefix(surfaces.MACOS_APP)
            rel_parts = PurePosixPath(rel).parts
            if (
                not plan.test_path(path)
                and "Tests" not in rel_parts
                and not rel.startswith("scripts/test-")
                and not path.endswith(".md")
                and name != ".gitignore"
            ):
                result.add((ORBIT_MACOS,), f"{path}: Orbit.app source, resource, or packaging input", path)
            if path not in plan.DARWIN_AGENT_PACKAGING:
                continue
        if path in RELEASE_WORKFLOWS:
            _workflow(root, path, base, result)
        if member is not None and _feature_gated(root, workspace, member, path, result):
            continue
        if per_path or path == CORE_YAML:  # the recipe is always named, so the simulation can drop it alone
            for binary in plan.plan(workspace, None, {path}).releases:
                why = (f"{path}: compiled into orbit-core-yaml (include_str!) today, reaches {binary}"
                       if path == CORE_YAML else f"{path}: release input of {binary} (plan.py)")
                result.add(BINARY_ARTIFACTS[binary], why, path)
                releases.add(binary)
                if path != CORE_YAML:
                    attributed[binary].add(path)
    gated = {p for p in result.excluded if p in orbit_paths}
    if not per_path or base is not None:
        # Base comparisons (resolved inputs, manifests) belong to no single path: take plan.py's
        # whole answer, without the feature-gated files excluded above.
        releases |= set(current.releases if not gated else orbit_current(
            root, {p for p in orbit_paths if p not in gated}, base, False).releases)
    return {"releases": releases, "gated": gated, "attributed": dict(attributed)}


def _feature_gated(root, workspace, folder, path, result):
    """A root member's module behind a feature no resolved root build enables: in no binary."""
    pk = next(pk for pk, (_, f) in workspace.members.items() if f == folder)
    package = workspace.packages[pk]
    targets = [(set(t["kind"]), Path(t["src_path"]).resolve().relative_to(root).as_posix(),
                tuple(t.get("required-features", ()))) for t in package["targets"]]
    enabled = set(workspace.nodes.get(pk, {}).get("features", ()))
    compiled, feature = production_file(root, folder, targets, enabled, path)
    if compiled is not None:
        return False
    result.excluded[path] = (f"compiled only with feature {feature!r}, which no resolved build of "
                             f"{package['name']} enables (plan.py still counts it today)")
    return True


def _workflow(root, path, base, result):
    jobs = RELEASE_WORKFLOWS[path]
    if base is None:
        result.uncertain(path, f"defines release jobs {sorted(jobs)}: give a base to compare them")
        return
    old = git_show(root, base, path)
    new_blocks = workflow_blocks((root / path).read_text())
    old_blocks = workflow_blocks(old) if old is not None else {}
    if old_blocks.get("") != new_blocks.get(""):
        for job, ids in jobs.items():
            result.add(ids, f"{path}: workflow settings above jobs changed (read by {job})", path)
    for job, ids in jobs.items():
        if old_blocks.get(job) != new_blocks.get(job):
            result.add(ids, f"{path}: release job {job} changed", path)


def _conn(root, paths, result, graph, older, generated_unchanged, unknown):
    """Conn Server and Conn, plus the shared contracts crates, through Conn's Cargo graphs."""
    includes = surfaces.included_by(root)
    test_only = surfaces.test_readers(root)
    exporter_inputs = []
    embeds = None

    def embedded():
        nonlocal embeds
        if embeds is None:
            embeds = embed_folders(root, graph())
            if older is not None:
                embeds += embed_folders(root, graph(), older.commit)
        return embeds

    for path in paths:
        g = None

        def seed(folder, why):
            for product, ids in graph().products({folder}).items():
                result.add(ids, f"{path}: {why}, reaches {graph().names.get(product, product)}", path)

        # 1. A Rust source of a Conn or contracts package includes it outside tests.
        readers = sorted(set(includes.get(path, ())) - test_only.get(path, set()))
        for reader in readers:
            g = graph()
            package = g.package_of(reader)
            if package is None:
                if not surfaces.under(reader, "contracts"):
                    result.uncertain(path, f"included by {reader}, outside every Conn package")
                continue
            seed(package, f"included by {reader}")
        # 1b. A file below a RustEmbed folder (now or at base) of a Conn or contracts package: selected
        # when a production folder's filters take it, else its exclusions wait for the other rules.
        filtered = []
        if surfaces.under(path, "conn") or surfaces.under(path, "contracts"):
            doubts = len(result.uncertainties)
            _, selected, filtered = _embedded(path, embedded(), result, graph())
            if selected or len(result.uncertainties) > doubts:
                continue
        # 1c. A file a packaging script copies, even from inside a package folder (chrome.json).
        packaging = PACKAGING.get(PACKAGING_ALIASES.get(path, path))
        if packaging or any(path.startswith(t) for t in PACKAGING_TREES):
            ids, why = packaging or next(v for t, v in PACKAGING_TREES.items() if path.startswith(t))
            if not plan.test_path(path):
                result.add(ids, f"{path}: {why}", path)
            continue
        # 2. A file of a path package that Conn builds (its own crates and the contracts crates).
        in_package = None
        if surfaces.under(path, "conn") or surfaces.under(path, "contracts"):
            g = graph()
            in_package = g.package_of(path)
        if in_package is not None:
            if plan.test_path(path):
                continue
            if PurePosixPath(path).name == "Cargo.toml":
                _manifest(root, path, in_package, result, graph(), older, seed)
                continue
            if PurePosixPath(path).name == "Cargo.lock":
                ws_config = _workspace_config(path)
                if ws_config is not None and ws_config[1] == "Cargo.lock":
                    _workspace_lock(root, path, ws_config[0], result, graph(), older)
                else:
                    result.uncertain(path, "lockfile of a package that is no Conn workspace")
                continue
            if not readers and _legal_beside_build_script(root, path, in_package, g, result, seed):
                if filtered and path in result.excluded:
                    result.excluded[path] = "; ".join([*filtered, result.excluded[path]])
                continue
            compiled, why = production_file(root, in_package, g.targets.get(in_package, []),
                                            g.features.get(in_package, set()), path)
            if compiled is None:
                if path.startswith(EXPORTER) or _exporter_feature(root, in_package, why):
                    exporter_inputs.append(path)
                result.excluded[path] = (f"compiled only with feature {why!r}, which no product build of "
                                         f"{g.names[in_package]} enables")
            elif compiled:
                seed(in_package, f"{why} of {g.names[in_package]}")
            elif why.startswith("outside every production target"):
                _outside_targets(path, in_package, readers, test_only, embedded(), result, g, filtered)
            continue
        if path.startswith(EXPORTER):
            if plan.test_path(path) or any(match(path, p) for p in surfaces.CONTRACTS_INERT):
                continue
            exporter_inputs.append(path)
            continue
        if not surfaces.under(path, "conn"):
            continue  # Orbit's own and contracts' tooling: _orbit placed them
        # 3. Workspace configuration, then what ships in nothing (packaging is placed in 1c).
        if path.startswith(SDK_HOST + "/"):
            shipped = sdk_host_files(root)
            rel = path.removeprefix(SDK_HOST + "/")
            if any(rel == f or rel.startswith(f + "/") for f in shipped) and not plan.test_path(path):
                result.add(CONN_SERVERS, f"{path}: SDK host file release-tarball.mjs copies", path)
                continue
        if path in surfaces.CONN_ALL:
            for ids in CONN_PRODUCTS.values():
                result.add(ids, f"{path}: checkout attributes reach every shipped Conn file", path)
            continue
        ws_config = _workspace_config(path)
        if ws_config is not None:
            folder, rel = ws_config
            if rel in LINT_CONFIG:
                continue
            if rel.startswith(BUILD_CONFIG):
                for product, ids in CONN_PRODUCTS.items():
                    workspace = graph().workspace_of(product)
                    if workspace is not None and surfaces.under(workspace.dir, folder):
                        result.add(ids, f"{path}: build configuration of {workspace.dir}", path)
                continue
            if rel in ("Cargo.toml", "Cargo.lock"):
                _workspace_lock(root, path, folder, result, graph(), older)
                continue
        # When the Mac packager drops its entire source tree, its own change already
        # selects Conn Server. A new or surviving file must still have a packaging rule.
        if path.startswith(f"{SERVER}/macos/") and MACOS_APP in paths and not (root / SERVER / "macos").exists():
            result.excluded[path] = f"removed Mac sources covered by {MACOS_APP}"
            continue
        if path in unknown:
            result.uncertain(path, "unknown Conn path (surfaces.py selects every check)")
            continue
        if LEGAL_NAME.match(PurePosixPath(path).name) and "/" not in path.removeprefix("conn/"):
            result.excluded[path] = "Conn's licence text: no package folder holds it and no packaging script copies it"
            continue
        none = next((why for patterns, why in CONN_NONE if any(match(path, p) for p in patterns)), None)
        if none is not None and LEGAL_NAME.match(PurePosixPath(path).name):
            # Licence and provenance texts say why they ship nowhere, Markdown ones included.
            result.excluded[path] = none
            continue
        if plan.test_path(path) or surfaces.is_prose(path) or path.endswith(".md") \
                or any(match(path, p) for p in surfaces.CONN_INERT):
            continue
        if none is not None:
            continue
        result.uncertain(path, "no rule places it in or out of a shipped artifact")

    if exporter_inputs and EXPORTED not in paths and not generated_unchanged:
        for path in exporter_inputs:
            result.uncertain(path, f"exporter input: {EXPORTED} is not in the diff and is not proven unchanged "
                                   "(pass generated_unchanged after the export matches)")


def _embedded(path, embeds, result, g):
    """Place a path below RustEmbed folders (declared now or at base). Returns (placed, selected, why):
    `selected` when a production folder's filters take it for some artifact, else `why` lists the
    exclusion of every folder it is below, for the caller to record once no other rule takes it.

    rust-embed-utils walks the folder (following links, hidden files included) and keeps a file when its
    PathMatcher does: with the include-exclude feature on, not excluded and, given includes, included.
    Whether the feature is on is read per artifact from the resolved graph for its Rust target."""
    placed, selected, why = False, False, []
    for embed in embeds:
        if embed.folder is None or not surfaces.under(path, embed.folder) or path == embed.folder:
            continue
        placed = True
        where = f'RustEmbed #[folder = "{embed.value}"] in {embed.source}'
        if embed.state == "test":
            why.append(f"below {where}, which only a test compiles")
            continue
        if embed.state.startswith("gated:"):
            why.append(f"below {where}, compiled only with feature {embed.state.removeprefix('gated:')!r}, "
                       f"which no product build of {g.names[embed.package]} enables")
            continue
        if embed.state != "production":
            why.append(f"below {where}, which no production target compiles")
            continue
        if embed.filtered is None:
            result.uncertain(path, f"below {where}, whose include/exclude attributes are not read here")
            continue
        for product, ids in g.products({embed.package}).items():
            name = g.names.get(product, product)
            for artifact in ids:
                if not embed.filtered:
                    result.add((artifact,), f"{path}: embedded by {where}, reaches {name}", path)
                    selected = True
                    continue
                on = [embed_filters_on(g, product, target) for target in RUST_TARGETS[artifact]]
                takes = embed.embeds(path)
                if takes is None:
                    result.uncertain(path, f"below {where}: a glob of {embed.includes + embed.excludes} "
                                           "is not modelled here")
                elif False in on and True not in on and None not in on:
                    result.add((artifact,), f"{path}: embedded by {where} (rust-embed's {EMBED_FILTER_FEATURE} "
                                            f"feature is off for {artifact}, so it takes every file), reaches {name}",
                               path)
                    selected = True
                elif None in on and not (takes is False and True in on):
                    result.uncertain(path, f"below {where}: whether rust-embed's {EMBED_FILTER_FEATURE} feature "
                                           f"is on for {artifact} is not decided by the resolved graph")
                elif takes:
                    result.add((artifact,), f"{path}: embedded by {where}, reaches {name}", path)
                    selected = True
                else:
                    why.append(f"below {where}, but its filters (include {embed.includes}, exclude "
                               f"{embed.excludes}) leave it out of {artifact}")
    return placed, selected, why


def _legal_beside_build_script(root, path, package, g, result, seed):
    """A licence or notice text in a package with a build script: placed by what the script reads.
    Returns True when placed."""
    scripts = [src for kinds, src, needs in g.targets.get(package, [])
               if "custom-build" in kinds and set(needs) <= g.features.get(package, set())]
    if not scripts or not LEGAL_NAME.match(PurePosixPath(path).name):
        return False
    answers = {src: build_script_reads(root, src, path) for src in scripts}
    if True in answers.values():
        src = next(s for s, a in answers.items() if a)
        seed(package, f"named by build script {src} of {g.names[package]}")
    elif None in answers.values():
        src = next(s for s, a in answers.items() if a is None)
        result.uncertain(path, f"licence or notice text beside build script {src} of {g.names[package]}, "
                               "which can read files it does not name")
    else:
        result.excluded[path] = (f"licence or notice text; build script {', '.join(scripts)} of "
                                 f"{g.names[package]} names no such file and lists no folder")
    return True


def _outside_targets(path, package, readers, test_only, embeds, result, g, filtered):
    """A package file outside every production target, with no build script beside it: excluded only
    with an explicit reason (filtered out of its RustEmbed folder, a licence or documentation text, a
    test input or a PACKAGE_NONE rule). Anything else is uncertain."""
    name = PurePosixPath(path).name
    if readers:
        return  # a production include selected it in rule 1
    unresolved = [e for e in embeds if e.package == package and e.folder is None and e.state == "production"]
    if unresolved:
        result.uncertain(path, f'{g.names[package]} declares RustEmbed #[folder = "{unresolved[0].value}"] '
                               f"in {unresolved[0].source}, which names no fixed folder")
        return
    if filtered:
        result.excluded[path] = "; ".join(filtered)
        return
    if test_only.get(path):
        result.excluded[path] = f"read only by tests ({', '.join(sorted(test_only[path]))})"
        return
    if LEGAL_NAME.match(name):
        result.excluded[path] = (f"licence or provenance text of {g.names[package]}: no production include, "
                                 "RustEmbed folder, build script or packaging script carries it")
        return
    if name.endswith(".md") or DOC_NAME.match(name) or surfaces.is_prose(path):
        result.excluded[path] = f"documentation of {g.names[package]}, outside its production targets"
        return
    for patterns, why in PACKAGE_NONE:
        if any(match(path, p) for p in patterns):
            result.excluded[path] = why
            return
    result.uncertain(path, f"file of {g.names[package]} outside its production targets that no build script, "
                           "RustEmbed folder, include, packaging script or rule places")


def _exporter_feature(root, folder, feature):
    """Whether the exporter enables `feature` of the package at `folder` (its only builder)."""
    try:
        manifest = plan.read_toml(root / EXPORTER / "Cargo.toml")
    except OSError:
        return False
    for dep in manifest.get("dependencies", {}).values():
        if isinstance(dep, dict) and dep.get("path") and feature in dep.get("features", ()):
            if (root / EXPORTER / dep["path"]).resolve() == (root / folder).resolve():
                return True
    return False


def _workspace_config(path):
    for ws in sorted(surfaces.CONN_WORKSPACES, key=lambda w: len(w.dir), reverse=True):
        if surfaces.under(path, ws.dir):
            rel = path.removeprefix(ws.dir + "/")
            if "/" not in rel or rel.startswith(".cargo/"):
                return ws.dir, rel
            return None
    return None


def sdk_host_files(root):
    """SDK_HOST_FILES in release-tarball.mjs: what the release folder takes from helpers/sdk-host."""
    text = (root / TARBALL).read_text()
    found = re.search(r"const SDK_HOST_FILES\s*=\s*\[([^\]]*)\]", text)
    if not found:
        raise ValueError(f"{TARBALL}: SDK_HOST_FILES not found")
    return re.findall(r'"([^"]+)"', found[1])


def _manifest(root, path, folder, result, g, older, seed):
    """A package manifest: compared with base, else uncertain (and conservatively selected)."""
    why = f"manifest of {g.names.get(folder, folder)}"
    if older is None:
        if g.products({folder}):
            seed(folder, why + " (no base: not compared)")
            result.uncertain(path, "manifest: give a base to compare its release fields and declarations")
        return
    old = git_show(root, older.commit, path)
    new_manifest = plan.release_manifest(plan.read_toml(root / path))
    if old is None or plan.release_manifest(tomllib.loads(old)) != new_manifest:
        seed(folder, why + " changed release fields or dependencies")
        return
    # Equal production manifest: a [patch] or inherited value can still move the resolution.
    _compare_products(root, path, result, g, older, {folder})


def _workspace_lock(root, path, folder, result, g, older):
    if older is None:
        for product, ids in CONN_PRODUCTS.items():
            workspace = g.workspace_of(product)
            if workspace is not None and workspace.dir == folder:
                result.add(ids, f"{path}: workspace manifest or lockfile (no base: not compared)", path)
        if any((ws := g.workspace_of(p)) is not None and ws.dir == folder for p in CONN_PRODUCTS):
            result.uncertain(path, "workspace manifest or lockfile: give a base to compare resolved release inputs")
        return
    old = git_show(root, older.commit, path)
    if path.endswith("Cargo.toml") and old is not None:
        if plan.root_release_config(tomllib.loads(old)) != \
                plan.root_release_config(plan.read_toml(root / path)):
            for product, ids in CONN_PRODUCTS.items():
                workspace = g.workspace_of(product)
                if workspace is not None and workspace.dir == folder:
                    result.add(ids, f"{path}: release profile or inherited workspace settings changed", path)
    _compare_products(root, path, result, g, older, None, folder)


def _compare_products(root, path, result, g, older, seeds, folder=None):
    """Re-resolve each affected product in its workspace at base and now; select those that differ."""
    for product, ids in CONN_PRODUCTS.items():
        if seeds is not None and product not in g.graphs.built(seeds):
            continue
        for ws in surfaces.CONN_WORKSPACES:
            if product not in g.graphs.members[ws.key]:
                continue
            if folder is not None and ws.dir != folder:  # nested workspaces keep their own lockfiles
                continue
            now = release_inputs(g.documents[ws.key], root, product, root / ws.dir / "Cargo.lock")
            then = release_inputs(older.metadata(ws), older.tree(), product, older.tree() / ws.dir / "Cargo.lock")
            if now != then:
                result.add(ids, f"{path}: resolved release inputs of {g.names[product]} differ from base", path)


# ---------------------------------------------------------------- command line


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("paths", nargs="+")
    parser.add_argument("--base")
    parser.add_argument("--generated-unchanged", action="store_true")
    args = parser.parse_args(argv)
    root = Path(run("git", "rev-parse", "--show-toplevel", cwd=Path.cwd()).decode().strip())
    try:
        answer = select(root, args.paths, generated_unchanged=args.generated_unchanged, base=args.base)
    except ValueError as error:
        print(f"release selection refused: {error}", file=sys.stderr)
        return 1
    json.dump(answer, sys.stdout, indent=2)
    print()
    return 1 if answer["uncertainties"] else 0


if __name__ == "__main__":
    sys.exit(main())
