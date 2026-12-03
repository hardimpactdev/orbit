#!/usr/bin/env python3
"""Fail unless CI builds Rust with the version that the shared runtime folder pins.

The recipe pins the Rust toolchain and cargo-nextest of every development container (`instances.runtime.rust` and
`instances.runtime.cargo-nextest` in apps/gateway/resources/machine-software/core.yaml). A container that builds with another
compiler than CI proves nothing, so both name one version, and the check is not satisfied by finding nothing:

- Rust. At least one CI file selects a toolchain, and every selection is an exact version equal to the recipe's, or is read from the
  recipe itself with `bin/rust-pin rust`, the one shared pin. A channel such as `stable`, a loose version and a value the check
  cannot trace fail it. So does a `dtolnay/rust-toolchain` step of the release workflow without a `toolchain` input, which floats to
  `stable`; its input must be the output of an earlier step of its job that runs `bin/rust-pin rust`, or an exact version.
- cargo-nextest. Where CI runs `cargo nextest`, the same holds for the release it installs (`bin/rust-pin cargo-nextest`, or an exact
  `get.nexte.st/<version>/linux`). A CI that runs no nextest has nothing to tie, and the check says so.

    python3 tools/check_rust_pins.py [ROOT]
"""
import json
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
RECIPE = 'apps/gateway/resources/machine-software/core.yaml'
# The CI files that choose a Rust toolchain.
TOOLCHAIN_FILES = ('.github/actions/agent-cargo-cache/action.yml', '.github/actions/rust-gateway-cargo/action.yml',
                   '.github/workflows/rust-gateway.yml')
# The workflow that builds the released agent installs its toolchain with an action, whose `toolchain` input defaults to `stable`.
RELEASE_FILES = ('.github/workflows/orbit-cli-release.yml',)
ACTION = 'dtolnay/rust-toolchain@'
STEP = re.compile(r'(?m)^\s*- (?=\w+:)')
STEP_OUTPUT = re.compile(r'\$\{\{\s*steps\.(\w+)\.outputs\.(\w+)\s*\}\}')
# `rustup toolchain install X ...`, `rustup default X`, `RUSTUP_TOOLCHAIN: X`; X may be quoted or a shell variable.
TOOLCHAIN = re.compile(r'(?:rustup (?:toolchain install|default)\s+|RUSTUP_TOOLCHAIN:\s*)(\S+)')
# `https://get.nexte.st/0.9.105/linux`.
NEXTEST = re.compile(r'get\.nexte\.st/([^/\s]+)/linux')
NEXTEST_USE = re.compile(r'cargo nextest|get\.nexte\.st')
EXACT = re.compile(r'\d+\.\d+\.\d+')
VARIABLE = re.compile(r'\$\{?(\w+)\}?')
SHARED = {'rust': re.compile(r'\$\(\s*bin/rust-pin rust\s*\)'), 'cargo-nextest': re.compile(r'\$\(\s*bin/rust-pin cargo-nextest\s*\)')}


def recipe_pins(root):
    """The versions that the recipe's runtime folder pins: {'rust': ..., 'cargo-nextest': ...}."""
    runtime = json.loads((root / RECIPE).read_text())['instances']['runtime']
    pins = {name: runtime[name]['version'] for name in ('rust', 'cargo-nextest')}
    for name, version in pins.items():
        if not EXACT.fullmatch(version):
            raise ValueError(f'{RECIPE}: {name} pins {version}, not an exact version')
    return pins


def resolve(value, text, tool):
    """What a CI value names: ('shared', None), ('exact', version) or ('other', the value as written)."""
    value = value.strip('"\'')
    variable = VARIABLE.fullmatch(value)
    if variable:
        assigned = re.search(rf'^\s*{variable.group(1)}=(.+)$', text, re.M)
        if not assigned:
            return 'other', value
        value = assigned.group(1).strip().strip('"\'')
        if SHARED[tool].fullmatch(value):
            return 'shared', None
    return ('exact', value) if EXACT.fullmatch(value) else ('other', value)


def action_selections(text):
    """The toolchain of each `dtolnay/rust-toolchain` step: ('omitted', None), ('shared', None), ('exact', version) or ('other', value)."""
    steps = [step for step in STEP.split(text)]
    found = []
    for index, step in enumerate(steps):
        if ACTION not in step:
            continue
        given = re.search(r'^\s*toolchain:\s*(.+?)\s*$', step, re.M)
        if not given:
            found.append(('omitted', None))
            continue
        value = given.group(1).strip('"\'')
        output = STEP_OUTPUT.fullmatch(value)
        if output:
            # The nearest earlier step with that id must write the output from the recipe's pin.
            earlier = [candidate for candidate in steps[:index] if re.search(rf'^\s*id:\s*{output.group(1)}\s*$', candidate, re.M)]
            written = earlier and re.search(rf'{output.group(2)}=\$\(\s*bin/rust-pin rust\s*\)', earlier[-1])
            found.append(('shared', None) if written else ('other', value))
        else:
            found.append(('exact', value) if EXACT.fullmatch(value) else ('other', value))
    return found


def selections(root):
    """Each Rust or nextest selection in CI: [(file, tool, kind, value)]."""
    found = []
    for name in TOOLCHAIN_FILES:
        path = root / name
        if path.is_file():
            text = path.read_text()
            found += [(name, 'rust', *resolve(value, text, 'rust')) for value in TOOLCHAIN.findall(text)]
    for name in RELEASE_FILES:
        path = root / name
        if path.is_file():
            found += [(name, 'rust', *selection) for selection in action_selections(path.read_text())]
    for path in sorted((root / '.github').rglob('*.y*ml')) if (root / '.github').is_dir() else []:
        text = path.read_text()
        name = str(path.relative_to(root))
        found += [(name, 'cargo-nextest', *resolve(value, text, 'cargo-nextest')) for value in NEXTEST.findall(text)]
        found += [(name, 'cargo-nextest', 'shared', None) for _ in SHARED['cargo-nextest'].findall(text)]
    return found


def nextest_users(root):
    """The CI files that run cargo nextest."""
    folder = root / '.github'
    return [str(path.relative_to(root)) for path in sorted(folder.rglob('*.y*ml')) if NEXTEST_USE.search(path.read_text())] if folder.is_dir() else []


def check(root):
    """(problems, notes): what fails the check, and what it could not tie."""
    recipe = recipe_pins(root)
    found = selections(root)
    problems, notes = [], []
    for name, tool, kind, value in found:
        if kind == 'omitted':
            problems.append(f'{name} installs Rust with dtolnay/rust-toolchain and no `toolchain` input, which floats to stable; the recipe pins {recipe[tool]}')
        elif kind == 'other':
            problems.append(f'{name} selects {tool} {value!r}, which is not an exact version or `bin/rust-pin {tool}`; the recipe pins {recipe[tool]}')
        elif kind == 'exact' and value != recipe[tool]:
            problems.append(f'{name} pins {tool} {value}, the recipe pins {recipe[tool]} ({RECIPE})')
    if not any(tool == 'rust' for _, tool, _, _ in found):
        problems.append('no CI file selects a Rust toolchain: expected `rustup toolchain install` of `bin/rust-pin rust` or of the recipe version '
                        f'{recipe["rust"]} in {", ".join(TOOLCHAIN_FILES)}')
    users = nextest_users(root)
    if users and not any(tool == 'cargo-nextest' for _, tool, _, _ in found):
        problems.append(f'{", ".join(users)} runs cargo nextest, but no CI file installs it from `bin/rust-pin cargo-nextest` or `get.nexte.st/{recipe["cargo-nextest"]}/linux`')
    if not users:
        notes.append(f'no CI file runs cargo nextest, so the recipe pin {recipe["cargo-nextest"]} has no CI pin to tie yet')

    return problems, notes


def main(argv):
    root = Path(argv[1]) if len(argv) > 1 else ROOT
    problems, notes = check(root)
    for problem in problems:
        print(problem, file=sys.stderr)
    for note in notes:
        print(f'note: {note}')
    found = selections(root)
    print(f'{len(found)} CI pin(s) read against the recipe' + (f', {len(problems)} problem(s)' if problems else ''))
    return 1 if problems else 0


if __name__ == '__main__':
    sys.exit(main(sys.argv))
