#!/usr/bin/env python3
"""Checks the Xcode project's file references without opening DesignKit.

    python3 -I apps/ios/scripts/check_project.py

- The DesignKit package path in project.yml and every reference to it in Conn.xcodeproj agree,
  and it resolves to `design-kit/DesignKit` beside the repository checkout, never inside it.
  The package is private: CI only does the path arithmetic and checks it is absent.
- Every source path project.yml names exists, except build products (build/).
- project.yml's iOS deployment target is readable the way scripts/build-core.sh reads it.
"""

from __future__ import annotations

import os
from pathlib import Path
import re
import sys

import yaml

IOS = Path(__file__).resolve().parent.parent
REPO = IOS.parents[2]  # conn/apps/ios -> the monorepo root
EXPECTED = REPO.parent / "design-kit" / "DesignKit"


def problems(ios: Path = IOS, repo: Path = REPO) -> list[str]:
    found = []
    spec = yaml.safe_load((ios / "project.yml").read_text())
    package = (spec.get("packages") or {}).get("DesignKit") or {}
    path = package.get("path")
    if not path:
        return ["project.yml names no DesignKit package path"]
    resolved = Path(os.path.normpath(ios / path))
    expected = Path(os.path.normpath(repo.parent / "design-kit" / "DesignKit"))
    if resolved.is_relative_to(repo):
        found.append(f"DesignKit path {path} resolves inside the repository ({resolved})")
    if resolved != expected:
        found.append(f"DesignKit path {path} resolves to {resolved}, not {expected}")

    pbxproj = (ios / "Conn.xcodeproj/project.pbxproj").read_text()
    references = set(re.findall(r'(?:relativePath|path) = "?([^";]*design-kit[^";]*)"?;', pbxproj))
    references |= set(re.findall(r'XCLocalSwiftPackageReference "([^"]+)"', pbxproj))
    if not references:
        found.append("Conn.xcodeproj does not reference DesignKit; regenerate it from project.yml")
    for reference in sorted(references - {path}):
        found.append(f"Conn.xcodeproj references {reference}, project.yml {path}; regenerate it")

    for target, body in (spec.get("targets") or {}).items():
        for source in body.get("sources") or []:
            source = source["path"] if isinstance(source, dict) else source
            if not (ios / source).exists():
                found.append(f"{target}: source {source} does not exist")
        for dependency in body.get("dependencies") or []:
            framework = dependency.get("framework")
            if framework and not framework.startswith("build/") and not (ios / framework).exists():
                found.append(f"{target}: framework {framework} does not exist")

    target = re.findall(r'^ *iOS: "([0-9.]+)"$', (ios / "project.yml").read_text(), re.M)
    if not target:
        found.append("project.yml has no iOS deploymentTarget that scripts/build-core.sh can read")
    return found


def main() -> int:
    found = problems()
    for problem in found:
        print(f"check_project: {problem}", file=sys.stderr)
    if not found:
        print(f"check_project: DesignKit resolves to {EXPECTED} (outside the repository); sources exist")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
