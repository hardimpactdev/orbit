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
5. any workspace crate that takes a non-dev (`[dependencies]` or `[build-dependencies]`) dependency
   on a shipped Orbit binary crate (`orbit-hub`, `orbit-agent`, `orbit-dns`,
   `orbit-bus`): binaries stay decoupled so release-selection graphs stay narrow, and shared code
   lives in a library crate;
6. a Conn workspace that resolves an Orbit-only contract crate (`orbit-hub-operations`), even
   through another crate: a Hub-only contract change then builds and tests no Conn crate.

Usage: python3 contracts/check_boundaries.py [--offline] [--root DIR]
Exit status 0 when the boundary holds, 1 with one line per violation otherwise.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from pathlib import Path

# Each workspace manifest, relative to the repository root. `project_of` names its project.
WORKSPACES = (
    "Cargo.toml",
    "contracts/Cargo.toml",
    "apps/remote-control/Cargo.toml",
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
EXPORT_ONLY = {"orbit-hub-openapi"}
# Contract features only the exporter enables: product graphs resolve these crates without them.
EXPORT_FEATURES = {"orbit-hub-shared-operations": {"schema"}, "orbit-hub-operations": {"schema"}}
# Contract crates only Orbit and the contracts workspace resolve: no Conn workspace may reach them.
ORBIT_ONLY = {"orbit-hub-operations"}
# Independent Orbit release binaries: no workspace crate may depend on them in normal or build deps.
SHIPPED_BINARIES = {"orbit-hub", "orbit-agent", "orbit-dns", "orbit-bus"}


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
    # It compiles nothing, so it asks rustc itself and not the compiler cache. Cargo keeps a failed probe in
    # target/.rustc_info.json and repeats it, so one lost connection to the cache would fail every later run.
    env = {**os.environ, "RUSTC_WRAPPER": ""}
    # Each workspace builds with its own pinned toolchain: run from its folder.
    done = subprocess.run(command, cwd=(root / manifest).parent, env=env, capture_output=True, text=True)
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
            if dependency.get("kind") != "dev" and dependency["name"] in SHIPPED_BINARIES:
                found.append(
                    f"{where}: non-dev dependency on shipped binary crate `{dependency['name']}` is forbidden; "
                    f"extract shared code into a library crate"
                )
    if project_of(root, root / manifest) == "conn":
        for package in data["packages"]:
            if package["name"] in ORBIT_ONLY:
                found.append(f"{manifest}: resolves {package['name']}, which is Orbit's only; Conn shares "
                             f"orbit-hub-shared-operations")
    if project_of(root, root / manifest) != "contracts":
        # Resolved features, so one enabled through another path dependency is refused too.
        names = {package.get("id"): package["name"] for package in data["packages"]}
        for node in (data.get("resolve") or {}).get("nodes", []):
            name = names.get(node["id"], "")
            for feature in sorted(EXPORT_FEATURES.get(name, set()) & set(node.get("features", []))):
                found.append(f"{manifest}: {name} resolves its export-only feature `{feature}`")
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
