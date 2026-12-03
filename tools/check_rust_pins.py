#!/usr/bin/env python3
"""Fail when a CI Rust pin differs from the Rust pin of the shared runtime folder.

The recipe pins the Rust toolchain and cargo-nextest of every development container (`instances.runtime.rust` and
`instances.runtime.cargo-nextest` in apps/gateway/resources/machine-software/core.yaml). CI compiles with its own pin. A container
that builds with another compiler than CI proves nothing, so both name one version. The check reads the exact versions that the
Rust CI files name, and ignores a channel such as `stable`, which pins nothing. A CI file that does not exist yet is not read.

    python3 tools/check_rust_pins.py [ROOT]
"""
import json
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
RECIPE = 'apps/gateway/resources/machine-software/core.yaml'
# The CI files that choose a Rust toolchain, and the one that installs nextest.
TOOLCHAIN_FILES = ('.github/actions/rust-gateway-cargo/action.yml', '.github/workflows/rust-gateway.yml',
                   '.github/actions/agent-cargo-cache/action.yml')
NEXTEST_FILES = ('.github/actions/nextest/action.yml',)
# `rustup toolchain install 1.100.1 ...`, `rustup default 1.100.1`, `RUSTUP_TOOLCHAIN: 1.100.1`, `toolchain=1.100.1`.
TOOLCHAIN = re.compile(r'(?:rustup (?:toolchain install|default)\s+|RUSTUP_TOOLCHAIN:\s*|toolchain=)["\']?([A-Za-z0-9._-]+)')
# `https://get.nexte.st/0.9.105/linux`.
NEXTEST = re.compile(r'get\.nexte\.st/([A-Za-z0-9._-]+)/linux')
EXACT = re.compile(r'\d+\.\d+(?:\.\d+)?')


def recipe_pins(root):
    """The versions that the recipe's runtime folder pins: {'rust': ..., 'cargo-nextest': ...}."""
    runtime = json.loads((root / RECIPE).read_text())['instances']['runtime']
    return {name: runtime[name]['version'] for name in ('rust', 'cargo-nextest')}


def ci_pins(root):
    """Each exact version a CI file names: [(file, tool, version)], tool being 'rust' or 'cargo-nextest'."""
    found = []
    for tool, pattern, files in (('rust', TOOLCHAIN, TOOLCHAIN_FILES), ('cargo-nextest', NEXTEST, NEXTEST_FILES)):
        for name in files:
            path = root / name
            if path.is_file():
                found += [(name, tool, version) for version in pattern.findall(path.read_text()) if EXACT.fullmatch(version)]
    return found


def mismatches(root):
    """One message for each CI pin that differs from the recipe's."""
    recipe = recipe_pins(root)
    return [f'{name} pins {tool} {version}, the recipe pins {recipe[tool]} ({RECIPE})'
            for name, tool, version in ci_pins(root) if version != recipe[tool]]


def main(argv):
    root = Path(argv[1]) if len(argv) > 1 else ROOT
    problems = mismatches(root)
    for problem in problems:
        print(problem, file=sys.stderr)
    pins = ci_pins(root)
    print(f'{len(pins)} CI pin(s) checked against the recipe' + (f', {len(problems)} differ' if problems else ''))
    return 1 if problems else 0


if __name__ == '__main__':
    sys.exit(main(sys.argv))
