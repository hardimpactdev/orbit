#!/usr/bin/env python3
"""Keeps retired product names out of the repository, and the current ones in it.

The names in `RETIRED` were replaced (AGENTS.md, "Names"). This checks every tracked path, symbolic links included, and
the text of every tracked file, and refuses:

1. a retired name that no exception has, and one use more than an exception has;
2. an exception that is no longer used, or used less often than it says;
3. a tree that lost an identifier in `REQUIRED`: Orbit Agent's and Conn's current names, each where the product defines
   or writes it, so a rename that goes too far fails as well.

There are two kinds of exception. `ALLOWED` below holds what is true wherever it appears (HTTP 502, an exact symbol) and
files that are records as a whole. `naming-exceptions.json` holds everything else: per reason, each file with the exact
symbols it may hold and how many times. A further use in a listed file fails like one in a new file.

Usage: python3 contracts/check_naming_audit.py [--root DIR] [--shrink]
`--shrink` lowers the counts in naming-exceptions.json to what is there. It never adds or raises one: do that by hand,
under the reason it belongs to.
Exit status 0 when the names hold, 1 with one line per violation otherwise.
"""

from __future__ import annotations

import argparse
from collections import Counter, defaultdict
from dataclasses import dataclass
from fnmatch import fnmatchcase
import json
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent
EXCEPTIONS = "contracts/naming-exceptions.json"


def word(name: str) -> str:
    """`name` as a word of prose, snake_case, kebab-case, camelCase or SCREAMING_CASE, and its plural.

    `station` is a word of `orbit-station`, `station_zip`, `StationPin` and `STATION_SHA`, and is not one of
    `attestation`, `workstation` or `stationary`.
    """
    title, upper = name.capitalize(), name.upper()
    return rf"(?:(?<![A-Za-z]){name}s?|{title}s?)(?![a-z])|(?<![A-Z]){upper}S?(?![A-Z])"


# Rule name -> pattern. The first that matches at a position names the violation.
RETIRED = {
    "orbit-agent-bundle": r"dev\.hardimpact\.orbit-agent",
    "conn-bundle": r"com\.nckrtl\.(?:conn(?![A-Za-z])|ConnTests|remote-control)|dev\.conn\.gpui",
    "conn-screen": r"ConnScreen|conn-screen|CONN_SCREEN_",
    "conn-gpui": r"Conn GPUI|conn_gpui|ConnApp(?![a-z])",
    "orbit-app": r"OrbitApp(?![a-z])",
    "factory": r"FactoryPortal|(?i:factory[_-]portal)|Factory Portal|ext-factory|ORBIT_FACTORY_"
               r"|(?<![A-Za-z0-9_])(?:Factory|Factories)(?![A-Za-z])|(?<![A-Za-z0-9-])(?<!handler_)factory[_.]",
    "t3": r"(?i:t3code|t3tools)|(?<![A-Za-z0-9])[tT]3(?![a-z0-9])",
    "gateway": word("gateway"),
    "station": word("station"),
    "commander": word("commander"),
    "technician": word("technician"),
}
SCAN = re.compile("|".join(f"(?P<r{i}>{pattern})" for i, pattern in enumerate(RETIRED.values())))
RULES = tuple(RETIRED)
# Every retired name holds one of these in lower case. Searching for them first keeps the whole tree within seconds.
NEEDLES = ("gateway", "station", "commander", "technician", "factor", "t3", "com.nckrtl.", "dev.conn.gpui",
           "dev.hardimpact.orbit-agent", "connscreen", "conn-screen", "conn_screen_", "conn gpui", "conn_gpui",
           "connapp", "orbitapp")


@dataclass(frozen=True)
class Allow:
    reason: str
    # Whole identifiers, or a phrase with a space, `=` or `.`. Nothing longer that contains one is covered.
    symbols: tuple[str, ...] = ()
    # Files that are a record as a whole. Only recordings name a pattern (`*`).
    paths: tuple[str, ...] = ()

    def file(self, path: str) -> bool:
        return any(path == p or ("*" in p and fnmatchcase(path, p)) for p in self.paths)

    def pattern(self) -> re.Pattern:
        return re.compile("|".join(rf"(?<![\w-]){re.escape(s)}(?![\w-])" for s in self.symbols) or r"(?!)")


# The migrations that ran before the names changed, or that changed them. A migration never changes, so neither does this
# list. Their file names may be written elsewhere; the name of a migration that is not here is checked like any other.
MIGRATIONS = (
    "conn/apps/server/crates/conn-app-db/database/migrations/2026_12_01_000006_create_auth_tables.rs",
    "conn/apps/server/crates/conn-app-db/database/migrations/2026_12_21_000012_drop_t3_auth.rs",
    "crates/ext-conn/database/migrations/2026_12_26_950000_conn_rename_stock_theme.rs",
    "crates/ext-documents/database/migrations/2026_12_09_900000_project_documents.rs",
    "crates/ext-tasks/database/migrations/2026_12_09_960000_factory_project_settings.rs",
    "crates/ext-tasks/database/migrations/2026_12_09_960001_factory_dependency_merges.rs",
    "crates/ext-tasks/database/migrations/2026_12_09_960002_factory_project_observations.rs",
    "crates/ext-tasks/database/migrations/2026_12_09_960003_factory_maintenance_rounds.rs",
    "crates/ext-tasks/database/migrations/2026_12_09_960004_factory_ci_places.rs",
    "crates/ext-tasks/database/migrations/2026_12_17_950200_create_task_wake_requests.rs",
    "crates/ext-tasks/database/migrations/2026_12_18_950100_add_task_admission_refusal.rs",
    "crates/ext-tasks/database/migrations/2026_12_18_950200_create_task_checks_and_conversations.rs",
    "crates/ext-tasks/database/migrations/2026_12_18_950400_create_task_conversation_history.rs",
    "crates/ext-tasks/database/migrations/2026_12_18_950500_add_task_deploy_verification.rs",
    "crates/ext-tasks/database/migrations/2026_12_18_950600_add_task_conversation_export_status.rs",
    "crates/ext-tasks/database/migrations/2026_12_18_960000_factory_pull_state.rs",
    "crates/ext-tasks/database/migrations/2026_12_18_960100_factory_main_repairs.rs",
    "crates/ext-tasks/database/migrations/2026_12_18_960200_factory_main_repairs_resolved.rs",
    "crates/ext-tasks/database/migrations/2026_12_18_960300_create_factory_first_ci.rs",
    "crates/ext-tasks/database/migrations/2026_12_18_970000_create_task_merge_state.rs",
    "crates/ext-tasks/database/migrations/2026_12_19_950000_add_task_check_observations.rs",
    "crates/ext-tasks/database/migrations/2026_12_19_980000_create_task_brief_review_runs.rs",
    "crates/ext-tasks/database/migrations/2026_12_19_990000_drop_task_publish_modes.rs",
    "crates/ext-tasks/database/migrations/2026_12_24_960000_fold_factory_switch.rs",
    "crates/ext-tasks/database/migrations/2026_12_26_950000_fold_factory_tables.rs",
    "crates/hub-core/database/migrations/2026_12_07_000000_schema.rs",
    "crates/hub-core/database/migrations/2026_12_10_040000_github_webhook_events.rs",
    "crates/hub-core/database/migrations/2026_12_10_040001_fleet_rollout.rs",
    "crates/hub-core/database/migrations/2026_12_15_120000_ci_scaleset_proofs.rs",
    "crates/hub-core/database/migrations/2026_12_15_180000_ci_scaleset_macos.rs",
    "crates/hub-core/database/migrations/2026_12_18_120000_hub_broker_settings.rs",
    "crates/hub-core/database/migrations/2026_12_18_150000_node_dns_server_override.rs",
    "crates/hub-core/database/migrations/2026_12_18_200000_dns_publication.rs",
    "crates/hub-core/database/migrations/2026_12_18_200000_hub_broker_handoff.rs",
    "crates/hub-core/database/migrations/2026_12_19_000000_project_target_metadata.rs",
    "crates/hub-core/database/migrations/2026_12_19_000000_release_promotions.rs",
    "crates/hub-core/database/migrations/2026_12_19_090000_conn_node_held_subject.rs",
    "crates/hub-core/database/migrations/2026_12_20_120000_annotation_archive_purge.rs",
    "crates/hub-core/database/migrations/2026_12_20_190000_node_offline_since.rs",
    "crates/hub-core/database/migrations/2026_12_21_090000_cluster_router_lan_changes.rs",
    "crates/hub-core/database/migrations/2026_12_21_120000_conn_remote_control_port.rs",
    "crates/hub-core/database/migrations/2026_12_21_140000_instance_vm_observations.rs",
    "crates/hub-core/database/migrations/2026_12_23_130000_orbit_app_delivery_tools.rs",
    "crates/hub-core/database/migrations/2026_12_25_180000_hub_private_name.rs",
    "crates/hub-core/database/migrations/2026_12_25_190000_hub_nats_user.rs",
    "crates/hub-core/database/migrations/2026_12_26_120000_hub_release_names.rs",
    "crates/hub-core/database/migrations/2026_12_27_130000_scaleset_macos_agent_slot.rs",
    "crates/hub-core/database/migrations/2026_12_28_100000_signing_product_names.rs",
    "crates/hub-core/database/migrations/2026_12_28_110000_mac_app_names.rs",
    "crates/hub-core/database/migrations/2026_12_28_210000_annotation_conn_browser.rs",
)

ALLOWED = (
    # Other meanings of the word.
    Allow("HTTP 502 and 504", ("BAD_GATEWAY", "GATEWAY_TIMEOUT", "bad_gateway", "gateway_timeout", "Bad Gateway",
                               "Gateway Timeout")),
    Allow("the network gateway of an Incus or Docker bridge", ("bridge_gateway",)),
    Allow("the key a macOS bundle keeps the commit of the Orbit app in", ("OrbitAppCommit",)),
    Allow("the iPhone app keeps its bundle ID until its own cutover",
          ("com.nckrtl.conn.ios", "com.nckrtl.conn.ios.uitests")),
    Allow("Playwright's locator factory, in the page script Conn's preview injects",
          ("factory.generateLocator", "factory.chainLocators")),
    Allow("part of the integrity hash of @rollup/rollup-freebsd-arm64 in a lockfile", ("T3KYIzoZg",)),

    # Records that must not change.
    Allow("the upstream project's copyright notice, which its license requires", paths=("conn/LICENSE",)),
    Allow("this check, its tests and its list spell the names out",
          paths=("contracts/check_naming_audit.py", "contracts/test_check_naming_audit.py", EXCEPTIONS)),
    Allow("migrations", paths=MIGRATIONS),
    Allow("decision records",
          paths=("docs/decisions/0278-gate-task-delivery-with-review-and-delivery-receipts.mdx",
                 "docs/decisions/0279-drive-tasks-from-conn-server-events.mdx",
                 "docs/decisions/0280-allow-an-https-panel-dev-url.mdx",
                 "docs/decisions/0281-phase-7-retirement-inventory.mdx")),
    Allow("recorded sessions, replayed byte for byte",
          paths=("conn/apps/server/fixtures/sessions/*.ndjson", "conn/apps/server/crates/conn-provider-acp/testdata/*",
                 "conn/apps/server/crates/conn-provider-codex/testdata/*",
                 "conn/apps/server/crates/conn-provider-claude/testdata/*")),
)

# Identifiers that must stay: the name, a file that defines it or writes it for others, and the exact text there. A test's
# input, a mention in a comment or a longer name does not stand in for it.
REQUIRED = (
    ("orbit-agent", "crates/agent/Cargo.toml", 'name = "orbit-agent"'),
    ("dev.hardimpact.orbit.agent", "crates/agent-tools/src/agent_install/launchd.rs",
     'DEFAULT_UNIT: &str = "dev.hardimpact.orbit.agent"'),
    ("/nodes/{node}/agent", "docs/openapi.json", '"/api/v1/nodes/{node}/agent": {'),
    # The subject is built from two parts: the default prefix, which a Hub and its agents use unless told otherwise, and
    # the formatter.
    ("orbit.agent.", "crates/proto/src/lib.rs", 'DEFAULT_SUBJECT_PREFIX: &str = "orbit";'),
    ("orbit.agent.", "crates/proto/src/lib.rs", 'format!("{prefix}.agent.{node}.orders")'),
    ("ORBIT_AGENT_", "crates/agent/src/main.rs", 'var("ORBIT_AGENT_UNIT"'),
    ("conn-server", "conn/apps/server/crates/conn-server/Cargo.toml", 'name = "conn-server"'),
    ("dev.hardimpact.conn", "crates/proto/src/macos_signing.rs", 'identifier: "dev.hardimpact.conn"'),
    ("/api/v1/conn/", "docs/openapi.json", '"/api/v1/conn/me": {'),
    ("ext-conn", "crates/ext-conn/Cargo.toml", 'name = "orbit-ext-conn"'),
    ("conn-panel.json", "conn/apps/gpui/crates/conn-panel-browser/src/addons.rs",
     'MANIFEST_FILENAME: &str = "conn-panel.json"'),
    ("mcp__conn__", "conn/apps/server/crates/conn-provider-claude/src/launch.rs",
     'CONN_MCP_WILDCARD: &str = "mcp__conn__*"'),
    ("conn://thread/", "conn/apps/server/crates/conn-mcp/src/links.rs", 'format!("conn://thread/'),
    ("orbit://document/", "conn/crates/conn-state/src/orbit_document.rs", 'format!("orbit://document/'),
    ("orbit://task/", "crates/ext-tasks/src/tasks.rs", '(orbit://task/{id})")'),
)


def tracked(root: Path) -> list[str]:
    """Every path Git tracks: files, symbolic links and submodules."""
    listed = subprocess.run(["git", "ls-files", "-z"], cwd=root, check=True, capture_output=True).stdout
    # A path with an open merge conflict is listed once per side.
    return list(dict.fromkeys(p for p in listed.decode("utf-8", "surrogateescape").split("\0") if p))


def untracked(root: Path) -> list[str]:
    """Every non-ignored untracked file Git sees."""
    listed = subprocess.run(
        ["git", "ls-files", "-z", "--others", "--exclude-standard"],
        cwd=root, check=True, capture_output=True,
    ).stdout
    return list(dict.fromkeys(p for p in listed.decode("utf-8", "surrogateescape").split("\0") if p))


def read_text(path: Path) -> str:
    """The file's text, or nothing for a binary file and for what is no regular file: a link's target is read under its
    own path, or lies outside the repository. Every name is ASCII, so one character per byte is enough."""
    if path.is_symlink() or not path.is_file():
        return ""
    data = path.read_bytes()
    return "" if b"\0" in data[:8192] else data.decode("latin-1")


def matches(text: str):
    """The matches of `SCAN`, read on the lines that hold a needle."""
    lower, starts = text.lower(), set()
    for needle in NEEDLES:
        at = lower.find(needle)
        while at >= 0:
            starts.add(text.rfind("\n", 0, at) + 1)
            end = text.find("\n", at)
            at = lower.find(needle, end) if end >= 0 else -1
    for start in sorted(starts):
        end = text.find("\n", start)
        yield from SCAN.finditer(text, start, end if end >= 0 else len(text))


def symbol_at(text: str, start: int, end: int) -> str:
    """The whole identifier around a match: letters, digits, `_`, and `-` between them."""
    def joins(i: int) -> bool:
        if not 0 <= i < len(text):
            return False
        c = text[i]
        if c == "-":
            return 0 < i < len(text) - 1 and _name(text[i - 1]) and _name(text[i + 1])
        return _name(c)
    while joins(start - 1):
        start -= 1
    while joins(end):
        end += 1
    return text[start:end]


def _name(c: str) -> bool:
    return c == "_" or (c.isascii() and c.isalnum())


class Audit:
    def __init__(self, root: Path, allowed=ALLOWED, required=REQUIRED, exceptions: dict | None = None,
                 migrations=MIGRATIONS):
        self.root, self.allowed, self.required = root, allowed, required
        self.exceptions = load_exceptions(root) if exceptions is None else exceptions
        self.found: dict[str, dict[str, list[int]]] = defaultdict(dict)  # path -> symbol -> its lines (0: the path)
        self.rule_of: dict[tuple[str, str], str] = {}
        self.untracked_found: dict[str, dict[str, list[int]]] = defaultdict(dict)
        self.untracked_rule_of: dict[tuple[str, str], str] = {}
        self.used: Counter[int] = Counter()
        self.paths = tracked(root)
        self.untracked_paths = untracked(root)
        stems = sorted((Path(p).stem for p in migrations if SCAN.search(Path(p).stem)), key=len, reverse=True)
        self._symbols = [(-1, Allow("a migration's name", tuple(stems)).pattern()),
                         *((i, a.pattern()) for i, a in enumerate(allowed) if a.symbols)]
        for path in self.paths:
            self._scan(path, path, True, self.found, self.rule_of, record_used=True)
            self._scan(path, read_text(root / path), False, self.found, self.rule_of, record_used=True)
        # Non-ignored untracked files still fail on retired names, but never populate tracked debt or `self.used`.
        for path in self.untracked_paths:
            self._scan(path, path, True, self.untracked_found, self.untracked_rule_of, record_used=False)
            self._scan(path, read_text(root / path), False, self.untracked_found, self.untracked_rule_of,
                       record_used=False)

    def _scan(self, path: str, text: str, is_path: bool, found: dict[str, dict[str, list[int]]],
              rule_of: dict[tuple[str, str], str], *, record_used: bool) -> None:
        whole = next((i for i, a in enumerate(self.allowed) if a.file(path)), None)
        if whole is not None:
            if record_used:
                self.used[whole] += next(matches(text), None) is not None
            return
        spans, end = [], -1
        for match in matches(text):
            if match.start() > end:  # the first match of its line
                start, end = text.rfind("\n", 0, match.start()) + 1, text.find("\n", match.end())
                end = len(text) if end < 0 else end
                spans = [(m.start(), m.end(), i) for i, pattern in self._symbols
                         for m in pattern.finditer(text, start, end)]
            hit = next((i for s, e, i in spans if s <= match.start() and match.end() <= e), None)
            if hit is not None:
                if record_used:
                    self.used[hit] += 1
                continue
            symbol = symbol_at(text, match.start(), match.end())
            symbol = f"path:{symbol}" if is_path else symbol
            line = 0 if is_path else text.count("\n", 0, match.start()) + 1
            found[path].setdefault(symbol, []).append(line)
            rule_of.setdefault((path, symbol), RULES[int(match.lastgroup[1:])])

    def permitted(self, path: str, symbol: str) -> int:
        return sum(group["files"].get(path, {}).get(symbol, 0) for group in self.exceptions.values())

    def new_names(self) -> list[str]:
        out = []
        entries = [
            *((path, symbols, self.rule_of, True) for path, symbols in self.found.items()),
            *((path, symbols, self.untracked_rule_of, False) for path, symbols in self.untracked_found.items()),
        ]
        for path, symbols, rule_of, use_exceptions in sorted(entries, key=lambda item: item[0]):
            for symbol, lines in sorted(symbols.items(), key=lambda s: (s[1], s[0])):
                allowed = self.permitted(path, symbol) if use_exceptions else 0
                if len(lines) <= allowed:
                    continue
                where = f"{path}:{','.join(map(str, lines[:8]))}" if lines[0] else path
                much = f" {len(lines)} times where {allowed} may stay" if allowed else ""
                out.append(f"{where}: `{symbol.removeprefix('path:')}` uses a retired name "
                           f"({rule_of[path, symbol]}){much}; use the current one (AGENTS.md, \"Names\")")
        return out

    def stale(self) -> list[str]:
        out = []
        for path, symbol in sorted({(p, s) for g in self.exceptions.values() for p, ss in g["files"].items() for s in ss}):
            allowed, there = self.permitted(path, symbol), len(self.found.get(path, {}).get(symbol, ()))
            if there < allowed:
                out.append(f"{EXCEPTIONS}: {path} has `{symbol}` {there} times, not {allowed}; "
                           "run python3 contracts/check_naming_audit.py --shrink")
        return out + [f"contracts/check_naming_audit.py: the exception \"{a.reason}\" matches nothing; remove it"
                      for i, a in enumerate(self.allowed) if not self.used[i]]

    def shrink(self) -> None:
        """Lowers each count to the uses there are, and drops what is gone."""
        for group in self.exceptions.values():
            for path, symbols in list(group["files"].items()):
                for symbol in list(symbols):
                    spare = self.permitted(path, symbol) - len(self.found.get(path, {}).get(symbol, ()))
                    symbols[symbol] -= min(symbols[symbol], max(spare, 0))
                    if not symbols[symbol]:
                        del symbols[symbol]
                if not symbols:
                    del group["files"][path]

    def missing(self) -> list[str]:
        return [f"{path}: the current identifier `{name}` is gone (`{text}`); it is not a retired name"
                for name, path, text in self.required if text not in read_text(self.root / path)]

    def violations(self) -> list[str]:
        return self.new_names() + self.stale() + self.missing()


def load_exceptions(root: Path) -> dict:
    file = root / EXCEPTIONS
    return json.loads(file.read_text()) if file.is_file() else {}


def dump_exceptions(exceptions: dict) -> str:
    """One file per line, so two changes to different files merge."""
    groups = []
    for key, group in exceptions.items():
        files = ",\n".join(f"      {json.dumps(p)}: {json.dumps(dict(sorted(s.items())))}"
                           for p, s in sorted(group["files"].items()))
        if files:
            groups.append(f'  {json.dumps(key)}: {{\n    "reason": {json.dumps(group["reason"])},\n'
                          f'    "files": {{\n{files}\n    }}\n  }}')
    return "{\n" + ",\n".join(groups) + "\n}\n" if groups else "{}\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Refuses retired product names and requires the current ones.")
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--shrink", action="store_true", help="lower the counts to the uses there are; raises none")
    args = parser.parse_args(argv)
    root = Path(os.path.abspath(args.root))
    audit = Audit(root)
    if args.shrink:
        audit.shrink()
        (root / EXCEPTIONS).write_text(dump_exceptions(audit.exceptions))
    problems = audit.violations()
    for problem in problems:
        print(problem, file=sys.stderr)
    uses = sum(n for g in audit.exceptions.values() for s in g["files"].values() for n in s.values())
    print(f"naming audit: {len(audit.paths)} paths, {len(problems)} violations, "
          f"{uses} excepted uses, {len(audit.required)} current identifiers required")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
