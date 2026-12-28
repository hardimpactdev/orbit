#!/usr/bin/env python3
"""Check the flow charts: `python3 docs/flows/check.py`.

Fails when:

- a generated chart script is missing, stale or unexpected, or docs/flows-data.js remains;
- a page places a chart that has no `docs/flows/<path>.mmd`;
- a chart has a line the renderer (docs/sequence-diagram.js) does not draw: an arrow outside its `ARROWS` list, an unknown
  statement, a participant that is not declared, an unbalanced block, or a lane tone or icon it has no style for;
- a live proof (`chart` and `covers` in proofs/run.ts) names a chart that does not exist, unless
  docs/flows/uncharted.txt lists it. A listed chart that exists fails too, so the list only shrinks.

Check the supported Mermaid subset before publication and report source paths and line numbers.
"""
import argparse
import json
import re
import sys
from pathlib import Path

import build

DOCS = build.DOCS
FLOWS = build.FLOWS
ROOT = DOCS.parent
CATALOG = ROOT / 'proofs' / 'run.ts'
UNCHARTED = FLOWS / 'uncharted.txt'

BLOCKS = ('alt', 'loop', 'opt', 'par')
PARTICIPANT = re.compile(r'^participant\s+(\w+)(?:\s+as\s+(.+))?$')
BLOCK = re.compile(rf'^({"|".join(BLOCKS)})\b')
SECTION = re.compile(r'^(else|and)\b')
NOTE = re.compile(r'^Note\s+over\s+([\w,\s]+):\s*(.+)$')
LANE = re.compile(r'^%%\s*lane\s+(\w+)\s+(.*)$')
OUTCOME = re.compile(r'^%%\s*outcome\b(.*)$')
# Any Mermaid message, whatever its arrow: `A <arrow> B: text`. Tried only after the renderer's own arrows.
OTHER_MESSAGE = re.compile(r'^\w+?\s*((?:<<)?--?(?:>>|>|x|\)|/\||\\|\|/|\\\\)?)\s*\w+\s*:')
# A proof's own chart, or the charts it covers, in the catalog of proofs/run.ts.
PROVED = re.compile(r'\bchart: "([^"]+)"|\bcovers: \[([^\]]*)\]')


def renderer_arrows(source: str) -> list[str]:
    """The arrows docs/sequence-diagram.js draws, from its `ARROWS` list."""
    match = re.search(r'const ARROWS = \[([^\]]*)\]\s*;', source)
    if not match:
        raise SystemExit('docs/sequence-diagram.js: no `const ARROWS = [...]` list')
    arrows = re.findall(r"'([^']+)'", match.group(1))
    if not arrows:
        raise SystemExit('docs/sequence-diagram.js: the ARROWS list is empty')
    return arrows


def renderer_icons(source: str) -> set[str]:
    """The lane icons docs/sequence-diagram.js draws: the keys of the path table in its `icon` function and
    the former names it still draws."""
    start = source.index('function icon(')
    table = source[start:source.index('};', start)]
    former = re.search(r'^const FORMER_ICONS\b[^{]*\{([^}]*)\}', source, re.M)
    if former is None:
        raise SystemExit('docs/sequence-diagram.js: expected the FORMER_ICONS table')
    return set(re.findall(r'^\s+(\w+): `', table, re.M)) | set(re.findall(r'(\w+):', former[1]))


def stylesheet_tones(css: str) -> set[str]:
    """The tone variables both the light and the dark theme define: the names on each theme's `--gray:` line."""
    themes = [set(re.findall(r'--([a-z0-9-]+):', line)) for line in css.splitlines() if '--gray:' in line]
    if len(themes) != 2:
        raise SystemExit('docs/flow.css: expected one tone line (`--gray:` ...) for each of the two themes')
    return themes[0] & themes[1]


def check_chart(path: Path, arrows: list[str], icons: set[str], tones: set[str]) -> tuple[list[str], list[dict[str, str]]]:
    """Check the drawing and collect optional proof outcomes in source order.

    %% outcome: id | lane | status | code | summary

    --outcomes family/command prints a JSON array with these five string fields.
    Keep IDs stable and unique within the chart (lowercase words and digits
    separated by hyphens, starting with a letter). Lane is the participant ID
    responsible for the result. A 4xx or 5xx status means HTTP refusal without
    an Operation. Otherwise use the terminal Operation status and its public
    error code or result.outcome. Fields are required and cannot contain pipes.
    """
    name = path.relative_to(ROOT).as_posix()
    problems: list[str] = []
    message = re.compile(rf'^(\w+)\s*({"|".join(map(re.escape, arrows))})\s*(\w+)\s*:\s*(.+)$')
    participants: list[str] = []
    lanes: dict[str, tuple[int, dict[str, str]]] = {}
    outcomes: dict[str, dict[str, str]] = {}
    outcome_lanes: list[tuple[int, str]] = []
    open_blocks: list[int] = []
    started = False

    def problem(number: int, text: str) -> None:
        problems.append(f'{name}:{number}: {text}')

    def known(number: int, ident: str) -> None:
        if ident not in participants:
            problem(number, f'participant {ident} is not declared')

    for number, raw in enumerate(path.read_text().splitlines(), 1):
        line = raw.strip()
        if not line:
            continue
        if match := OUTCOME.match(line):
            body = match.group(1)
            fields = [field.strip() for field in body.removeprefix(':').split('|')]
            if not body.startswith(':') or len(fields) > 5:
                problem(number, 'expected %% outcome: id | lane | status | code | summary')
                continue
            if len(fields) < 5 or not all(fields):
                problem(number, 'all fields required for outcome: id | lane | status | code | summary')
                continue
            ident, lane, status, code, summary = fields
            if not re.fullmatch(r'[a-z][a-z0-9]*(?:-[a-z0-9]+)*', ident):
                problem(number, f'invalid outcome ID `{ident}`')
            elif ident in outcomes:
                problem(number, f'duplicate outcome ID `{ident}`')
            if status not in ('succeeded', 'failed', 'cancelled') and not re.fullmatch(r'[45][0-9]{2}', status):
                problem(number, f'invalid outcome status `{status}`')
            outcome_lanes.append((number, lane))
            outcomes[ident] = dict(id=ident, lane=lane, status=status, code=code, summary=summary)
            continue
        if match := LANE.match(line):
            options = dict(pair.split('=', 1) for pair in match.group(2).split() if '=' in pair)
            if len(options) != len(match.group(2).split()):
                problem(number, 'a lane option is not key=value')
            lanes[match.group(1)] = (number, options)
            continue
        if line.startswith('%%'):
            continue
        if line == 'sequenceDiagram':
            if started:
                problem(number, 'sequenceDiagram appears twice')
            started = True
            continue
        if not started:
            problem(number, 'the first statement must be sequenceDiagram')
            started = True
        if line == 'autonumber':
            continue
        if match := PARTICIPANT.match(line):
            if match.group(1) in participants:
                problem(number, f'participant {match.group(1)} is declared twice')
            participants.append(match.group(1))
            continue
        if BLOCK.match(line):
            open_blocks.append(number)
            continue
        if SECTION.match(line):
            if not open_blocks:
                problem(number, f'`{line.split()[0]}` outside a block')
            continue
        if line == 'end':
            if open_blocks:
                open_blocks.pop()
            else:
                problem(number, '`end` closes no block')
            continue
        if match := NOTE.match(line):
            for ident in match.group(1).split(','):
                known(number, ident.strip())
            continue
        if match := message.match(line):
            known(number, match.group(1))
            known(number, match.group(3))
            continue
        if match := OTHER_MESSAGE.match(line):
            problem(number, f'arrow `{match.group(1)}` is not drawn by docs/sequence-diagram.js (it draws {" ".join(arrows)})')
            continue
        problem(number, f'docs/sequence-diagram.js does not draw this line: {line}')

    for number in open_blocks:
        problem(number, 'block is never closed with `end`')
    if not started:
        problems.append(f'{name}: no sequenceDiagram')
    if not participants:
        problems.append(f'{name}: no participant')
    for ident, (number, options) in lanes.items():
        known(number, ident)
        tone = options.get('tone')
        if tone is not None and tone not in tones:
            problem(number, f'tone `{tone}` has no --{tone} variable in docs/flow.css for both themes')
        icon = options.get('icon')
        if icon is not None and icon not in icons:
            problem(number, f'icon `{icon}` is not drawn by docs/sequence-diagram.js')
    for number, lane in outcome_lanes:
        if lane not in participants:
            problem(number, f'outcome lane `{lane}` is not a declared participant')
    return problems, list(outcomes.values())


def check_placements(charts: set[str]) -> list[str]:
    problems = []
    for name, pages in build.placements().items():
        if name not in charts:
            where = ', '.join(page.relative_to(ROOT).as_posix() for page in pages)
            problems.append(f'{where}: places chart {name}, but docs/flows/{name}.mmd does not exist')
    return problems


def uncharted() -> list[str]:
    """The charts listed as not drawn yet, though a proof names them."""
    if not UNCHARTED.is_file():
        return []
    return [line.strip() for line in UNCHARTED.read_text().splitlines() if line.strip() and not line.startswith('#')]


def check_proofs(charts: set[str]) -> list[str]:
    """Each live proof names existing charts, or docs/flows/uncharted.txt lists them."""
    problems = []
    listed = uncharted()
    named = {name for chart, covers in PROVED.findall(CATALOG.read_text())
             for name in ([chart] if chart else re.findall(r'"([^"]+)"', covers))}
    if not named:
        problems.append('proofs/run.ts: no proof names a chart')
    if listed != sorted(set(listed)):
        problems.append('docs/flows/uncharted.txt: keep the list sorted, each chart once')
    for chart in listed:
        if chart not in named:
            problems.append(f'docs/flows/uncharted.txt: no proof names {chart}; remove the line')
        elif chart in charts:
            problems.append(f'docs/flows/uncharted.txt: chart {chart} exists now; remove the line')
    for chart in sorted(named - charts - set(listed)):
        problems.append(
            f'proofs/run.ts: chart {chart} does not exist: draw docs/flows/{chart}.mmd before the operation is built'
        )
    return problems


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument('--outcomes', metavar='CHART', help='export one chart’s proof outcomes as JSON')
    args = parser.parse_args()
    renderer = (DOCS / 'sequence-diagram.js').read_text()
    arrows = renderer_arrows(renderer)
    icons = renderer_icons(renderer)
    tones = stylesheet_tones((DOCS / 'flow.css').read_text())
    sources = sorted(FLOWS.rglob('*.mmd'))
    by_name = {source.relative_to(FLOWS).with_suffix('').as_posix(): source for source in sources}
    if args.outcomes is not None:
        if args.outcomes not in by_name:
            parser.error(f'unknown chart: {args.outcomes}')
        problems, outcomes = check_chart(by_name[args.outcomes], arrows, icons, tones)
        if problems:
            for line in problems:
                print(line, file=sys.stderr)
            return 1
        print(json.dumps(outcomes, indent=2))
        return 0

    charts = set(by_name)
    problems = []
    for source in sources:
        errors, _ = check_chart(source, arrows, icons, tones)
        problems += errors
    problems += check_placements(charts)
    problems += check_proofs(charts)
    if not problems and build.main(['--check']) != 0:
        return 1
    for line in problems:
        print(line, file=sys.stderr)
    if problems:
        print(f'docs/flows/check.py: {len(problems)} problem(s)', file=sys.stderr)
        return 1
    placed = set(build.placements())
    print(
        f'docs/flows: {len(charts)} chart(s) drawn by docs/sequence-diagram.js ({" ".join(arrows)}), '
        f'{len(charts - placed)} not placed on a page, {len(uncharted())} proved without a chart'
    )
    return 0


if __name__ == '__main__':
    sys.exit(main())
