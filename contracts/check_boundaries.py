#!/usr/bin/env python3
"""Checks the Cargo dependency boundary between the monorepo's Rust workspaces.

It reads `cargo metadata --locked` for each workspace, so a stale lockfile fails too, and refuses:

1. a package from a retired source (the orbit-php `orbit-nats` pin);
2. a contract crate (under `contracts/`) with a path dependency outside `contracts/` or a git
   dependency: a contract depends on no product implementation;
3. a path dependency from one project (Orbit or Conn) into the other's tree: they meet only in
   `contracts/`;
4. a product crate (Orbit or Conn) that uses an export-only contract crate (the offline OpenAPI
   exporter) or resolves an export-only feature (the wire types' JSON Schemas): no runtime build
   carries the schema tooling;
5. a shipped Orbit binary crate (`orbit-gateway`, `orbit-agent`, `orbit-dns`) depending on another
   shipped Orbit binary crate in non-dev `[dependencies]` (directly or transitively): shared
   primitives belong in a shared library crate so edits to one binary never fan out into another
   binary's release graph.

Usage: python3 contracts/check_boundaries.py [--offline] [--root DIR]
Exit status 0 when the boundary holds, 1 with one line per violation otherwise.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path

# Each workspace manifest, relative to the repository root. `project_of` names its project.
WORKSPACES = (
    "Cargo.toml",
    "contracts/Cargo.toml",
    "conn/Cargo.toml",
    "conn/apps/server/Cargo.toml",
    "conn/apps/gpui/Cargo.toml",
)
CONTRACTS = Path("contracts")
# Sources no workspace may resolve any longer, with the reason.
RETIRED_SOURCES = {
    "git+https://github.com/hardimpactdev/orbit-php": "the orbit-nats pin is retired; use contracts/",
}
# Contract crates only the contracts workspace builds: the exporter that writes docs/openapi.json.
EXPORT_ONLY = {"orbit-gateway-openapi"}
# Contract features only the exporter enables: product graphs resolve these crates without them.
EXPORT_FEATURES = {"orbit-gateway-operations": {"schema"}}
# Shipped Orbit binaries stay decoupled in non-dev `[dependencies]` (and `[build-dependencies]`)
# so private modules of one binary never become release inputs of another (`test_release_selection.py`).
FORBIDDEN_BINARY_DEPS = {
    "orbit-gateway": {"orbit-agent", "orbit-dns"},
    "orbit-agent": {"orbit-gateway", "orbit-dns"},
    "orbit-dns": {"orbit-gateway", "orbit-agent"},
}


def project_of(root: Path, manifest: Path) -> str:
    """The project a manifest belongs to: contracts, conn or orbit."""
    rel = manifest.resolve().relative_to(root)
    if rel.parts[:1] == CONTRACTS.parts:
        return "contracts"
    if rel.parts[:1] == ("conn",):
        return "conn"
    return "orbit"


def metadata(root: Path, manifest: str, offline: bool) -> dict:
    command = ["cargo", "metadata", "--locked", "--format-version", "1", "--manifest-path", str(root / manifest)]
    if offline:
        command.append("--offline")
    # Each workspace builds with its own pinned toolchain: run from its folder.
    done = subprocess.run(command, cwd=(root / manifest).parent, capture_output=True, text=True)
    if done.returncode != 0:
        raise RuntimeError(f"{manifest}: cargo metadata --locked failed:\n{done.stderr.strip()}")
    return json.loads(done.stdout)


def violations(root: Path, manifest: str, data: dict) -> list[str]:
    """Every boundary violation in one workspace's metadata."""
    found: list[str] = []
    for package in data["packages"]:
        source = package.get("source") or ""
        for retired, reason in RETIRED_SOURCES.items():
            if source.startswith(retired):
                found.append(f"{manifest}: {package['name']} {package['version']} comes from {retired}: {reason}")
        # Only the crates this checkout owns (members and path packages) declare boundary edges.
        if source:
            continue
        own = project_of(root, Path(package["manifest_path"]))
        for dependency in package["dependencies"]:
            where = f"{manifest}: {package['name']} -> {dependency['name']}"
            if own == "contracts" and (dependency.get("source") or "").startswith("git+"):
                found.append(f"{where}: a contract crate may not use a git dependency")
            path = dependency.get("path")
            if not path:
                continue
            target = project_of(root, Path(path) / "Cargo.toml")
            if own == "contracts" and target != "contracts":
                found.append(f"{where}: a contract crate may depend on no product crate ({path})")
            elif own != "contracts" and target not in (own, "contracts"):
                found.append(f"{where}: {own} reaches into {target} ({path}); share it through contracts/")
            if own != "contracts" and dependency["name"] in EXPORT_ONLY:
                found.append(f"{where}: {dependency['name']} is export-only (contracts/ builds it, no product)")
    if project_of(root, root / manifest) != "contracts":
        # Resolved features, so one enabled through another path dependency is refused too.
        names = {package.get("id"): package["name"] for package in data["packages"]}
        for node in (data.get("resolve") or {}).get("nodes", []):
            name = names.get(node["id"], "")
            for feature in sorted(EXPORT_FEATURES.get(name, set()) & set(node.get("features", []))):
                found.append(f"{manifest}: {name} resolves its export-only feature `{feature}`")
    if manifest == "Cargo.toml":
        # Check transitive normal/build path dependencies between shipped Orbit binary crates.
        local_deps: dict[str, set[str]] = {}
        for package in data["packages"]:
            if package.get("source"):
                continue
            local_deps[package["name"]] = {
                dep["name"]
                for dep in package["dependencies"]
                if dep.get("path") and dep.get("kind") != "dev"
            }
        for binary, forbidden in FORBIDDEN_BINARY_DEPS.items():
            if binary not in local_deps:
                continue
            seen: set[str] = set()
            stack = list(local_deps[binary])
            while stack:
                dep = stack.pop()
                if dep in seen:
                    continue
                seen.add(dep)
                if dep in forbidden:
                    found.append(
                        f"{manifest}: {binary} depends on shipped binary crate {dep} in non-dev "
                        f"dependencies; extract shared code into a library crate"
                    )
                stack.extend(local_deps.get(dep, ()))
    return found


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--offline", action="store_true", help="pass --offline to cargo metadata")
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    args = parser.parse_args(argv)
    root = args.root.resolve()
    found: list[str] = []
    for manifest in WORKSPACES:
        try:
            found += violations(root, manifest, metadata(root, manifest, args.offline))
        except RuntimeError as error:
            found.append(str(error))
    for line in found:
        print(line, file=sys.stderr)
    if not found:
        print(f"dependency boundary holds across {len(WORKSPACES)} workspaces")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
