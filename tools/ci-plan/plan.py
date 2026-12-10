"""Plan CI and release builds from the resolved workspace and a Git diff."""

import argparse
from collections import defaultdict, deque
from dataclasses import dataclass
import json
import posixpath
from pathlib import Path, PurePosixPath
import re
import subprocess
import tarfile
import tempfile
import tomllib

TARGET = "x86_64-unknown-linux-gnu"
PROOF = "orbit-slice6-proof"
BINARIES = ("orbit-gateway", "orbit-agent")
NATS_PACKAGES = {
    "orbit-agent", "orbit-gateway", "orbit-gateway-core", "orbit-gateway-projects",
    "orbit-gateway-schedules", "orbit-gateway-websockets",
}
CONFIG = {".cargo/config", ".cargo/config.toml", "rust-toolchain", "rust-toolchain.toml"}
TEST_CONFIG = {"clippy.toml", ".clippy.toml", ".config/nextest.toml", ".github/workflows/ci.yml"}
INCLUDE = re.compile(
    r'\binclude_(?:str|bytes)!\s*\(\s*'
    r'(?:(concat!\s*\(\s*env!\("CARGO_MANIFEST_DIR"\)\s*,\s*))?"([^"\\]+)"'
)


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


def test_path(path):
    parts = PurePosixPath(path).parts
    return any(
        p in {"tests", "testdata", "fixtures", "benches", "examples"}
        or p.endswith(("_tests", "_tests.rs", "_fixtures"))
        or p == "tests.rs"
        for p in parts
    )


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
        self.doctests = {
            name for pk, (name, _) in self.members.items()
            if any(target["doctest"] for target in packages[pk].get("targets", []))
        }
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

    def includes(self, changed):
        tests, release = set(), set()
        for name, path in self.paths.items():
            for source in (self.root / path).rglob("*.rs"):
                relative = source.relative_to(self.root).as_posix()
                for match in INCLUDE.finditer(source.read_text()):
                    folder = path if match[1] else posixpath.dirname(relative)
                    file = match[2].lstrip("/") if match[1] else match[2]
                    included = posixpath.normpath(posixpath.join(folder, file))
                    if included in changed:
                        tests.add(name)
                        # Test fixtures are also included inside inline test modules.
                        # README and the node-add docs are read by access.rs's tests.
                        if not (test_path(relative) or test_path(included)
                                or included in {"README.md", "docs/api/node/add.mdx"}):
                            release.add(name)
        return tests, release


def closure(seeds, graph):
    seen = set(seeds)
    queue = deque(seeds)
    while queue:
        for dependent in graph.get(queue.popleft(), ()):
            if dependent not in seen:
                seen.add(dependent)
                queue.append(dependent)
    return seen


@dataclass
class Plan:
    packages: list[str]
    doctests: list[str]
    releases: list[str]
    docs: bool
    hud: bool
    proof: bool
    swamp: bool = False

    def outputs(self):
        return {
            "rust": bool(self.packages),
            "packages": " ".join(self.packages),
            "nats_packages": " ".join(p for p in self.packages if p in NATS_PACKAGES),
            "macos_agent": "orbit-agent" in self.packages,
            "doctests": " ".join(self.doctests),
            "releases": json.dumps(self.releases, separators=(",", ":")),
            "gateway_changed": "orbit-gateway" in self.releases,
            "agent_changed": "orbit-agent" in self.releases,
            "docs": self.docs,
            "hud": self.hud,
            "proof": self.proof,
            "swamp": self.swamp,
        }


def plan(current, base, changed):
    sources, release = current.includes(changed)
    if "docs/openapi.json" in changed:
        # Gateway build.rs also reads OpenAPI to generate the inputs checked by mcp_tests.rs.
        sources.add("orbit-gateway")
        release.add("orbit-gateway")
    all_tests = bool(changed & (CONFIG | TEST_CONFIG | {"Cargo.toml", "Cargo.lock"}))
    all_tests |= any(p.startswith("tools/ci-plan/") for p in changed)
    if all_tests:
        sources.update(current.paths)
    if changed & CONFIG:
        release.update(current.paths)

    if base:
        old_root = read_toml(base.root / "Cargo.toml")
        new_root = read_toml(current.root / "Cargo.toml")
        if root_release_config(old_root) != root_release_config(new_root):
            release.update(current.paths)
        for binary in BINARIES:
            if current.release_inputs(binary) != base.release_inputs(binary):
                release.add(binary)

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

    affected = closure(sources, current.normal)
    tests = affected | {dependent for p in affected for dependent in current.dev[p]}
    proof = any(path.startswith("dev/fanout/") for path in changed)
    if proof:
        tests.add(PROOF)
    else:
        tests.discard(PROOF)
    release = closure(release, current.normal)
    swamp = all_tests or "docs/openapi.json" in changed or any(p.startswith("swamp/") for p in changed)
    return Plan(sorted(tests), sorted(tests & current.doctests),
                [p for p in BINARIES if p in release],
                any(p.startswith("docs/") for p in changed) or ".github/workflows/ci.yml" in changed,
                any(p.startswith("apps/hud/") for p in changed), proof, swamp)


def with_base(root, base, changed):
    current = metadata(root)
    if not any(path == "Cargo.lock" or path.endswith("Cargo.toml") for path in changed):
        return plan(current, None, changed)
    with tempfile.TemporaryDirectory() as folder:
        # Keep the checkout and its index intact while resolving the old lockfile.
        with tempfile.TemporaryFile() as archive:
            subprocess.run(["git", "archive", base], cwd=root, stdout=archive, check=True)
            archive.seek(0)
            with tarfile.open(fileobj=archive) as tar:
                tar.extractall(folder, filter="data")
        return plan(current, metadata(Path(folder).resolve()), changed)


def changed_paths(root, base):
    # Turning off rename detection gives both endpoints, including deleted paths.
    names = run("git", "diff", "--no-renames", "--name-only", "-z", base, "HEAD", "--", cwd=root)
    return set(names.decode().split("\0")) - {""}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("base", help="commit to diff against HEAD, or 'all' for a push without a base")
    args = parser.parse_args()
    root = Path(run("git", "rev-parse", "--show-toplevel").decode().strip()).resolve()
    if args.base == "all":
        current = metadata(root)
        result = Plan(sorted(current.paths), sorted(current.doctests), list(BINARIES), True, True, True, True)
    else:
        result = with_base(root, args.base, changed_paths(root, args.base))
    for name, value in result.outputs().items():
        print(f"{name}={json.dumps(value) if isinstance(value, bool) else value}")


if __name__ == "__main__":
    main()
