#!/usr/bin/env python3
"""Fail unless CI builds Rust with the version that the shared runtime folder pins.

The recipe pins the Rust toolchain and cargo-nextest of every development container (`instances.runtime.rust` and
`instances.runtime.cargo-nextest` in apps/gateway/resources/machine-software/core.yaml). A container that builds with another
compiler than CI proves nothing, so both name one version, and the check is not satisfied by finding nothing:

- Rust. At least one CI file selects a toolchain, and every selection is an exact version equal to the recipe's, or is read from the
  recipe itself with `bin/rust-pin rust`, the one shared pin. A channel such as `stable`, a loose version and a value the check
  cannot trace fail it. So does a `dtolnay/rust-toolchain` step of the release workflow without a `toolchain` input, which floats to
  `stable`. The workflow is parsed as YAML and checked job by job: the `toolchain` input is an exact version, or the output of a
  step that comes earlier in the same job, whose `run` writes exactly that output key (`echo "<key>=..." >> "$GITHUB_OUTPUT"`)
  from `bin/rust-pin rust`, strictly (`set -euo pipefail`, an exact-version test), with the workflow-level `env` constant
  `ORBIT_RUST_FALLBACK`, equal to the recipe's pin, for a release commit from before the pin reader existed.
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
FALLBACK = 'ORBIT_RUST_FALLBACK'
STEP_OUTPUT = re.compile(r'\$\{\{\s*steps\.([\w-]+)\.outputs\.([\w-]+)\s*\}\}')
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


def pin_step_flaws(step, output, env):
    """What a step that writes `output` from the recipe's pin lacks: [] when it holds, else a short reason each.

    `step` is the parsed step and `env` the `env` of the workflow, job and step that apply to it. Only the lines of its `run` that
    are not shell comments count, so a commented-out `set -euo pipefail` is no `set -euo pipefail`.
    """
    lines = [line for line in str(step.get('run', '')).splitlines() if not line.lstrip().startswith('#')]
    run = '\n'.join(lines)
    # The `echo "<key>=..."` must start with the whole key, so a producer of `pinned_rust` does not write `rust`.
    writes = re.compile(rf'^\s*echo\s+"{re.escape(output)}=\$(?:rust|\{{rust\}})"\s*>>\s*"?\$GITHUB_OUTPUT"?\s*$')
    checks = (
        (any(writes.match(line) for line in lines), f'writes no output `{output}` with `>> "$GITHUB_OUTPUT"`'),
        (re.search(r'^\s*rust=\$\(\s*bin/rust-pin rust\s*\)\s*$', run, re.M), 'does not read `bin/rust-pin rust`'),
        (re.search(r'^\s*set -euo pipefail\s*$', run, re.M), 'lacks `set -euo pipefail`, so a failed read would not fail the step'),
        (re.search(r'\[\[\s+"\$rust"\s+=~ \^\[0-9\]', run), 'has no exact-version test, so an empty read would pass'),
        (re.search(rf'\$\{{?{FALLBACK}\}}?', run), 'has no fallback for a release commit without bin/rust-pin'),
        (FALLBACK in env['workflow'], f'has no workflow-level `env` {FALLBACK}'),
        (FALLBACK not in env['job'] and FALLBACK not in env['step'], f'runs where a job or step `env` overrides {FALLBACK}'),
    )
    return [reason for ok, reason in checks if not ok]


def release_selections(text):
    """The toolchain selections of the release workflow, from its parsed jobs: [(kind, value)].

    Each `dtolnay/rust-toolchain` step gives ('omitted', None), ('shared', None), ('exact', version) or ('other', value). The workflow's
    `ORBIT_RUST_FALLBACK` gives ('exact', version) or ('other', value). A step output is read from earlier steps of the same job only:
    `steps.<id>` is job-scoped, and the order of `steps` is the order they run in.
    """
    import yaml

    try:
        workflow = yaml.safe_load(text)
    except yaml.YAMLError as error:
        return [('other', f'(not valid YAML: {str(error).splitlines()[0]})')]
    workflow = workflow if isinstance(workflow, dict) else {}
    workflow_env = workflow.get('env') if isinstance(workflow.get('env'), dict) else {}
    found = []
    if FALLBACK in workflow_env:
        value = str(workflow_env[FALLBACK])
        found.append(('exact', value) if EXACT.fullmatch(value) else ('other', value))
    jobs = workflow.get('jobs') if isinstance(workflow.get('jobs'), dict) else {}
    for job in jobs.values():
        steps = [step for step in (job.get('steps') or []) if isinstance(step, dict)] if isinstance(job, dict) else []
        job_env = job.get('env') if isinstance(job.get('env'), dict) else {}
        for index, step in enumerate(steps):
            if not str(step.get('uses', '')).startswith(ACTION):
                continue
            given = step['with'].get('toolchain') if isinstance(step.get('with'), dict) else None
            if given is None:
                found.append(('omitted', None))
                continue
            value = str(given)
            output = STEP_OUTPUT.fullmatch(value.strip())
            if not output:
                found.append(('exact', value) if EXACT.fullmatch(value) else ('other', value))
                continue
            earlier = [candidate for candidate in steps[:index] if candidate.get('id') == output.group(1)]
            if not earlier:
                found.append(('other', f'{value} (no earlier step of the job has that id)'))
                continue
            producer = earlier[-1]
            env = {'workflow': workflow_env, 'job': job_env, 'step': producer.get('env') if isinstance(producer.get('env'), dict) else {}}
            flaws = pin_step_flaws(producer, output.group(2), env)
            found.append(('other', f'{value} (the step {output.group(1)} {flaws[0]})') if flaws else ('shared', None))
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
            found += [(name, 'rust', *selection) for selection in release_selections(path.read_text())]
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
