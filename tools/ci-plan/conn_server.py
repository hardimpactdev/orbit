"""The Linux Conn Server's selection, as conn-server-linux.yml's main push reads it.

    python3 tools/ci-plan/conn_server.py select <base|all>

`select` prints `selected=`, `publish=` (the builds-main switch) and `reasons=` (JSON) for that
run's `GITHUB_OUTPUT`, and writes the reasons to standard error. `all`, a push without a base,
selects the Conn Server, because every check would run.

plan.py stays the fleet's planner with its own imports (test_planner_reuse.py), so this module,
not plan.py, imports the release selector.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys

import plan
import publishing
import release_selection
import surfaces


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
    """(plan.py's Orbit plan, the surfaces selection, the Linux Conn Server decision) for HEAD against `base`."""
    graph = Graph(root)
    if base == "all":
        orbit, selection = plan.plan_all(root)
        return orbit, selection, {"selected": True, "reasons": ["every check runs: no base to compare with"]}
    changed = plan.changed_paths(root, base)
    selection = surfaces.select(changed, root, graph.graphs)
    full = bool(selection.full)
    orbit = plan.with_base(root, base, selection.orbit_paths, full)
    server = release_selection.conn_server_linux(root, sorted(changed), base=base, graph=graph.conn,
                                             selection=selection)
    return orbit, selection, server


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    selecting = commands.add_parser("select")
    selecting.add_argument("base")
    args = parser.parse_args(argv)
    root = Path(plan.run("git", "rev-parse", "--show-toplevel").decode().strip()).resolve()
    try:
        _, _, server = decide(root, args.base)
    except ValueError as error:
        print(f"::error::Linux Conn Server selection refused: {error}", file=sys.stderr)
        return 1
    for reason in server["reasons"]:
        print(f"conn-server-linux: {reason}", file=sys.stderr)
    print(f"selected={json.dumps(server['selected'])}")
    print(f"publish={json.dumps(publishing.enabled('builds-main'))}")
    print(f"reasons={json.dumps(server['reasons'], separators=(',', ':'))}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
