"""The Linux Agent Station's selection, as ci.yml's checks and station-linux.yml's main push read it.

    python3 tools/ci-plan/station.py plan [--explain] <base|all>
    python3 tools/ci-plan/station.py select <base|all>
    python3 tools/ci-plan/station.py graph-log <unittest -v log>

`plan` is ci.yml's plan for pull requests, merge groups and manual runs. It prints what
`plan.py [--explain] <base|all>` prints, adds the `station-linux` check job to `selected` when
`release_selection.station_linux` selects the Station, and prints `station_linux=true|false`.
The plan digest is plan.py's, taken before that job is added. A main push runs plan.py itself, so
ci.yml on main never runs or waits for the Station, and a pull request's proof still matches main's
plan. Conn's Cargo graphs load once for both the plan and the Station decision.

`select` is station-linux.yml's plan. It prints `selected=`, `publish=` (the builds-main switch),
`reasons=` (JSON), and the push's `tree=`, `base_tree=` and `plan_digest=` (the name of ci.yml's tree
proof, which github.py station-checks requires) for that run's `GITHUB_OUTPUT`, and writes the
reasons to standard error.
`all`, a push without a base, selects the Station, because every check would run.

`graph-log` reads `ORBIT_TEST_RELEASE_GRAPH=1 python3 -m unittest discover -s tools/ci-plan -v`
output. It exits 1 unless the run passed and every module in REAL_GRAPH_MODULES ran a positive number
of cases with none skipped. A skipped real-graph case would be a check that silently did not run.

plan.py stays the fleet's planner with its own imports (test_planner_reuse.py), so this module,
not plan.py, imports the release selector.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import sys

import plan
import publishing
import release_selection
import surfaces

CHECK_JOB = "station-linux"
# The suites whose real-graph cases protected CI must run, every one of them.
REAL_GRAPH_MODULES = ("test_release_selection", "test_apple_signing_plan")
CASE = re.compile(r"^(\w+) \((\w+)\.[\w.]+\)")


def graph_log(text: str) -> tuple[dict, list[str]]:
    """Per module in REAL_GRAPH_MODULES, {"ran": n, "skipped": [cases]}, and the problems."""
    counts = {module: {"ran": 0, "skipped": []} for module in REAL_GRAPH_MODULES}
    pending = None
    for line in text.splitlines():
        found = CASE.match(line)
        if found:
            pending = (found[2], found[1])
        if pending is None or " ... " not in line:
            continue
        module, case = pending
        pending = None
        if module in counts:
            outcome = line.rsplit(" ... ", 1)[1]
            counts[module]["ran"] += 1
            if outcome.startswith("skipped"):
                counts[module]["skipped"].append(case)
    problems = []
    for module, count in counts.items():
        if count["ran"] - len(count["skipped"]) <= 0:
            problems.append(f"{module}: no case ran")
        if count["skipped"]:
            problems.append(f"{module}: skipped {count['skipped']}")
    tail = [line for line in text.splitlines() if line.strip()][-1:] or [""]
    if not re.match(r"^OK\b", tail[0]) or not re.search(r"^Ran [1-9][0-9]* tests? in ", text, re.M):
        problems.append(f"the suite did not pass: {tail[0]!r}")
    return counts, problems


class Graph:
    """Conn's Cargo graphs, loaded on first use and shared by surfaces.select and the selector."""

    def __init__(self, root):
        self.root = root
        self.loaded = None

    def conn(self):
        if self.loaded is None:
            self.loaded = release_selection.load_conn(self.root)
        return self.loaded

    def graphs(self):
        return self.conn().graphs


def decide(root: Path, base: str):
    """(plan.py's Orbit plan, the surfaces selection, the Station decision) for HEAD against `base`."""
    graph = Graph(root)
    if base == "all":
        orbit, selection = plan.plan_all(root)
        return orbit, selection, {"selected": True, "reasons": ["every check runs: no base to compare with"]}
    changed = plan.changed_paths(root, base)
    selection = surfaces.select(changed, root, graph.graphs)
    full = bool(selection.full)
    orbit = plan.with_base(root, base, selection.orbit_paths, full)
    station = release_selection.station_linux(root, sorted(changed), base=base, graph=graph.conn,
                                               selection=selection)
    return orbit, selection, station


def plan_outputs(orbit, selection, station) -> dict:
    """plan.py's outputs, plus the Station check when the Station is selected."""
    result = plan.outputs(orbit, selection)
    wanted = bool(station["selected"])
    if wanted:
        selected = sorted(set(json.loads(result["selected"])) | {CHECK_JOB})
        assert set(selected) <= set(surfaces.CHECK_JOBS), selected
        result["selected"] = json.dumps(selected, separators=(",", ":"))
    result["station_linux"] = wanted
    return result


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    planning = commands.add_parser("plan")
    planning.add_argument("base")
    planning.add_argument("--explain", action="store_true")
    selecting = commands.add_parser("select")
    selecting.add_argument("base")
    logging = commands.add_parser("graph-log")
    logging.add_argument("log", type=Path)
    args = parser.parse_args(argv)
    if args.command == "graph-log":
        counts, problems = graph_log(args.log.read_text())
        for module, count in counts.items():
            print(f"{module}: {count['ran']} real-graph cases ran, {len(count['skipped'])} skipped")
        for problem in problems:
            print(f"::error::{problem}", file=sys.stderr)
        return 1 if problems else 0
    root = Path(plan.run("git", "rev-parse", "--show-toplevel").decode().strip()).resolve()
    try:
        orbit, selection, station = decide(root, args.base)
    except ValueError as error:
        print(f"::error::Linux Station selection refused: {error}", file=sys.stderr)
        return 1
    for reason in station["reasons"]:
        print(f"station-linux: {reason}", file=sys.stderr)
    if args.command == "select":
        print(f"selected={json.dumps(station['selected'])}")
        print(f"publish={json.dumps(publishing.enabled('builds-main'))}")
        print(f"reasons={json.dumps(station['reasons'], separators=(',', ':'))}")
        # What binds the Station to its protected validation (github.py station-checks): the tree, its
        # base tree and plan.py's digest of this push, the name ci.yml's tree proof carries.
        print(f"tree={plan.run('git', 'rev-parse', 'HEAD^{tree}', cwd=root).decode().strip()}")
        base_tree = "" if args.base == "all" else plan.run(
            "git", "rev-parse", f"{args.base}^{{tree}}", cwd=root).decode().strip()
        print(f"base_tree={base_tree}")
        print(f"plan_digest={plan.outputs(orbit, selection)['plan_digest']}")
        return 0
    if args.explain:
        for line in selection.full:
            print(f"full: {line}", file=sys.stderr)
        for path in selection.unknown:
            print(f"conservative: {path}", file=sys.stderr)
    for name, value in plan_outputs(orbit, selection, station).items():
        print(f"{name}={json.dumps(value) if isinstance(value, bool) else value}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
