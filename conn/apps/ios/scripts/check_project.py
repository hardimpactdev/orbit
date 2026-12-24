#!/usr/bin/env python3
"""Checks the Xcode project's file references and confirms it is self-contained.

    python3 -I apps/ios/scripts/check_project.py

- Neither project.yml nor Conn.xcodeproj may reference any external DesignKit / design-kit
  package or path, and no Swift source under Conn/ may import DesignKit.
- Every source path project.yml names exists, except build products (build/).
- project.yml's iOS deployment target is readable the way scripts/build-core.sh reads it.
"""

from __future__ import annotations

import json
from pathlib import Path
import re
import subprocess
import sys

IOS = Path(__file__).resolve().parent.parent
REPO = IOS.parents[2]  # conn/apps/ios -> the monorepo root
FORBIDDEN_REF_RE = re.compile(r"design[-_]?kit", re.I)
FORBIDDEN_IMPORT_RE = re.compile(r"^\s*import\s+DesignKit\b", re.M)


def load_spec(text: str) -> dict:
    # Xcode's isolated Python has no PyYAML. macOS ships Psych with system Ruby.
    # Keep the spec on stdin and propagate parser failures without echoing its contents.
    if sys.platform == "darwin":
        parser = (
            "text = STDIN.read; "
            "abort unless Psych.parse_stream(text).children.size <= 1; "
            "puts JSON.generate(Psych.safe_load(text))"
        )
        result = subprocess.run(
            ["/usr/bin/ruby", "--disable-gems", "-rpsych", "-rjson", "-e", parser],
            input=text, capture_output=True, encoding="utf-8",
        )
        if result.returncode:
            raise ValueError("Could not parse project.yml as a single YAML document")
        return json.loads(result.stdout) or {}

    import yaml

    return yaml.safe_load(text) or {}


def problems(ios: Path = IOS, repo: Path = REPO) -> list[str]:
    _ = repo
    found = []
    spec_text = (ios / "project.yml").read_text(encoding="utf-8")
    spec = load_spec(spec_text)

    if FORBIDDEN_REF_RE.search(spec_text):
        found.append("project.yml references forbidden DesignKit/design-kit package or path")

    packages = spec.get("packages") or {}
    if isinstance(packages, dict) and any(FORBIDDEN_REF_RE.search(str(k)) for k in packages):
        found.append("project.yml packages must not include DesignKit")

    pbxproj = (ios / "Conn.xcodeproj/project.pbxproj").read_text(encoding="utf-8")
    if FORBIDDEN_REF_RE.search(pbxproj):
        found.append("Conn.xcodeproj/project.pbxproj references DesignKit/design-kit; regenerate it from project.yml")

    conn_dir = ios / "Conn"
    if conn_dir.is_dir():
        for swift_file in sorted(conn_dir.rglob("*.swift")):
            if FORBIDDEN_IMPORT_RE.search(swift_file.read_text(encoding="utf-8")):
                rel = swift_file.relative_to(ios).as_posix()
                found.append(f"{rel} imports forbidden module DesignKit")

    for target, body in (spec.get("targets") or {}).items():
        for source in body.get("sources") or []:
            source = source["path"] if isinstance(source, dict) else source
            if not (ios / source).exists():
                found.append(f"{target}: source {source} does not exist")
        for dependency in body.get("dependencies") or []:
            pkg = dependency.get("package")
            if pkg and FORBIDDEN_REF_RE.search(str(pkg)):
                found.append(f"{target}: forbidden package dependency {pkg}")
            framework = dependency.get("framework")
            if framework and not framework.startswith("build/") and not (ios / framework).exists():
                found.append(f"{target}: framework {framework} does not exist")

    target = re.findall(r'^ *iOS: "([0-9.]+)"$', spec_text, re.M)
    if not target:
        found.append("project.yml has no iOS deploymentTarget that scripts/build-core.sh can read")
    return found


def main() -> int:
    found = problems()
    for problem in found:
        print(f"check_project: {problem}", file=sys.stderr)
    if not found:
        print("check_project: project.yml, Conn.xcodeproj, and Conn/ sources are self-contained (no DesignKit)")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
