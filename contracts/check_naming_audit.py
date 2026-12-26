#!/usr/bin/env python3
"""Keeps retired product names out of the repository, and the current ones in it.

The names in `RETIRED` were replaced (AGENTS.md, "Names"). This reads every tracked path and text file and refuses:

1. a retired name that neither `ALLOWED` nor the debt list has;
2. a debt entry whose name is gone: the list only gets shorter (`--shrink` rewrites it);
3. an `ALLOWED` entry that no longer matches anything;
4. a tree that lost an identifier in `REQUIRED`: Orbit Agent's and Conn's current names, each in the file that defines
   it, so a rename that goes too far fails as well.

`ALLOWED` is permanent: a third party's term, a record that must not change, or a former name that is still read on
purpose. Each entry names exact files or an exact symbol, with its reason.

`naming-audit-debt.json` is temporary: the internal identifiers and comments the rename has not reached. It lists each
file with the exact symbols that file may still hold. A new file, or a new symbol in a listed file, fails. Another use of
a listed symbol in the same file does not, so code that calls an unrenamed function can still be edited.

Usage: python3 contracts/check_naming_audit.py [--root DIR] [--shrink]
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
DEBT = "contracts/naming-audit-debt.json"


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
ANY = frozenset(RULES)


@dataclass(frozen=True)
class Allow:
    reason: str
    # Exact tracked paths. Only a reason that covers recordings names a pattern (`*`).
    paths: tuple[str, ...] = ()
    # The exact text around the retired name. Without one, the rules hold for the whole of each path.
    symbol: str = ""
    rules: frozenset[str] = ANY

    def covers(self, path: str, rule: str) -> bool:
        """Whether it holds for `rule` (`""`: any) in `path`."""
        return (not rule or rule in self.rules) and (not self.paths or any(
            path == p or ("*" in p and fnmatchcase(path, p)) for p in self.paths))


def only(*rules: str) -> frozenset[str]:
    return frozenset(rules)


GATEWAY = only("gateway")
# Migrations whose bodies name a table, column or value as it was when they ran. A migration never changes, so the list
# is complete: a new one that has to name a former table adds itself.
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
)

ALLOWED = (
    # The audit itself.
    Allow("this check, its tests, its debt list and its handoff spell the names out",
          ("contracts/check_naming_audit.py", "contracts/test_check_naming_audit.py", DEBT, "contracts/naming-handoff.md")),
    Allow("the table that says what each product was called", ("AGENTS.md",)),

    # Other meanings of the word.
    Allow("HTTP 502 and 504",
          symbol=r"BAD_GATEWAY|GATEWAY_TIMEOUT|bad_gateway|gateway_timeout|(?i:bad gateway|gateway timeout)", rules=GATEWAY),
    Allow("the network gateway of a route", ("crates/firewall/src/netread.rs",), r"gateway", GATEWAY),
    Allow("the network gateway of an Incus or Docker bridge", symbol=r"bridge_gateway", rules=GATEWAY),
    Allow("Simlock's own setting",
          ("conn/apps/server/crates/conn-settings/src/lib.rs", "conn/apps/server/crates/conn-settings/src/generated.rs",
           "conn/apps/server/crates/conn-settings/src/secrets.rs", "conn/apps/server/crates/conn-server/src/scopes.rs",
           "conn/apps/server/crates/conn-contract/tests/fixtures/sampled.jsonl"), r"gatewayUrl", GATEWAY),
    Allow("the name of a glyph the diagrams draw", symbol=r"icon=gateway", rules=GATEWAY),
    Allow("the reserved DNS label", ("crates/hub-core/src/validation/domain.rs",), r'"gateway"|gateway\.dev\.test', GATEWAY),
    Allow("a commit of the Orbit app, not the retired executable", symbol=r"OrbitAppCommit", rules=only("orbit-app")),

    # Former names that are read on purpose.
    Allow("saved document links hold this host for good",
          ("conn/crates/conn-orbit/src/documents.rs", "conn/apps/gpui/crates/conn-desktop/src/control.rs",
           "conn/apps/gpui/crates/conn-markdown/src/markdown.rs", "conn/apps/gpui/crates/conn-markdown/src/thread_links.rs"),
          r"(?i:gateway\.orbit)", GATEWAY),
    Allow("the iPhone app keeps its bundle ID until its own cutover",
          symbol=r"com\.nckrtl\.conn\.ios", rules=only("conn-bundle")),

    # Records that must not change.
    Allow("the MIT notice names the copyright holder", ("conn/LICENSE",), r"T3 Tools", only("t3")),
    Allow("migrations", MIGRATIONS),
    Allow("decision records",
          ("docs/decisions/0278-gate-task-delivery-with-review-and-delivery-receipts.mdx",
           "docs/decisions/0279-drive-tasks-from-conn-server-events.mdx",
           "docs/decisions/0280-allow-an-https-panel-dev-url.mdx",
           "docs/decisions/0281-phase-7-retirement-inventory.mdx")),
    Allow("recorded sessions, replayed byte for byte",
          ("conn/apps/server/fixtures/sessions/*.ndjson", "conn/apps/server/crates/conn-provider-acp/testdata/*",
           "conn/apps/server/crates/conn-provider-codex/testdata/*",
           "conn/apps/server/crates/conn-provider-claude/testdata/*")),
)

# Identifiers that must stay: the name, a file that defines or serves it, and the exact text there. A mention in a comment
# or a longer name does not stand in for the definition.
REQUIRED = (
    ("orbit-agent", "crates/agent/Cargo.toml", 'name = "orbit-agent"'),
    ("dev.hardimpact.orbit.agent", "crates/agent-tools/src/agent_install/launchd.rs",
     'DEFAULT_UNIT: &str = "dev.hardimpact.orbit.agent"'),
    ("/nodes/{node}/agent", "docs/openapi.json", '"/api/v1/nodes/{node}/agent": {'),
    ("orbit.agent.", "crates/proto/src/lib.rs", '"orbit.agent.local.orders"'),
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
    ("orbit://task/", "conn/apps/gpui/crates/conn-app/src/ui_tests/panels_takeover.rs",
     'handle_deep_link("orbit://task/42"'),
)


def tracked(root: Path) -> list[str]:
    """Every tracked path that is a file here; a symbolic link's target is read under its own path."""
    listed = subprocess.run(["git", "ls-files", "-z"], cwd=root, check=True, capture_output=True).stdout
    paths = (p for p in listed.decode("utf-8", "surrogateescape").split("\0") if p)
    return [p for p in paths if (root / p).is_file() and not (root / p).is_symlink()]


def read_text(path: Path) -> str:
    """The file's text, or nothing for a binary file. Every name is ASCII, so one character per byte is enough."""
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
    def __init__(self, root: Path, allowed=ALLOWED, required=REQUIRED, debt: dict[str, list[str]] | None = None):
        self.root, self.allowed, self.required = root, allowed, required
        self.debt = load_debt(root) if debt is None else debt
        self.found: dict[str, dict[str, int]] = defaultdict(dict)  # path -> symbol -> first line (0: the path itself)
        self.rule_of: dict[tuple[str, str], str] = {}
        self.used: Counter[int] = Counter()
        self.paths = tracked(root)
        self.migrations = re.compile("|".join(sorted(
            (re.escape(Path(p).stem) for p in self.paths if "/migrations/" in p and SCAN.search(Path(p).stem)),
            key=len, reverse=True)) or r"(?!)")
        self._symbols = [(i, a, re.compile(a.symbol)) for i, a in enumerate(allowed) if a.symbol]
        self._whole = [(i, a) for i, a in enumerate(allowed) if not a.symbol]
        for path in self.paths:
            self._scan(path, path, True)
            self._scan(path, read_text(root / path), False)

    def _scan(self, path: str, text: str, is_path: bool) -> None:
        if not is_path and (every := next((i for i, a in self._whole if a.rules == ANY and a.covers(path, "")), None)) is not None:
            self.used[every] += next(matches(text), None) is not None
            return
        spans = None
        for match in matches(text):
            rule = RULES[int(match.lastgroup[1:])]
            whole = next((i for i, a in self._whole if a.covers(path, rule)), None)
            if whole is not None:
                self.used[whole] += 1
                continue
            if spans is None:
                spans = [(m.start(), m.end(), -1) for m in self.migrations.finditer(text)]
                spans += [(m.start(), m.end(), i) for i, a, s in self._symbols
                          if not a.paths or any(a.covers(path, r) for r in a.rules) for m in s.finditer(text)]
            hit = next((i for s, e, i in spans if s <= match.start() and match.end() <= e
                        and (i < 0 or self.allowed[i].covers(path, rule))), None)
            if hit is not None:
                self.used[hit] += 1
                continue
            symbol = symbol_at(text, match.start(), match.end())
            if is_path:
                symbol = f"path:{symbol}"
            if symbol not in self.found[path]:
                self.found[path][symbol] = 0 if is_path else text.count("\n", 0, match.start()) + 1
                self.rule_of[path, symbol] = rule

    def remaining(self) -> dict[str, list[str]]:
        """The debt list without the entries whose name is gone. It never gains one."""
        kept = {p: [s for s in symbols if s in self.found.get(p, {})] for p, symbols in self.debt.items()}
        return {p: symbols for p, symbols in kept.items() if symbols}

    def new_names(self) -> list[str]:
        out = []
        for path, symbols in sorted(self.found.items()):
            listed = set(self.debt.get(path, ()))
            out += [f"{path}{f':{line}' if line else ''}: `{symbol.removeprefix('path:')}` uses a retired name "
                    f"({self.rule_of[path, symbol]}); use the current one (AGENTS.md, \"Names\")"
                    for symbol, line in sorted(symbols.items(), key=lambda s: (s[1], s[0])) if symbol not in listed]
        return out

    def stale(self) -> list[str]:
        kept = self.remaining()
        gone = [f"{DEBT}: {path} no longer has `{symbol}`; run python3 contracts/check_naming_audit.py --shrink"
                for path, symbols in sorted(self.debt.items()) for symbol in symbols if symbol not in kept.get(path, ())]
        return gone + [f"contracts/check_naming_audit.py: the exception \"{a.reason}\" matches nothing; remove it"
                       for i, a in enumerate(self.allowed) if not self.used[i]]

    def missing(self) -> list[str]:
        out = []
        for name, path, text in self.required:
            file = self.root / path
            if not file.is_file() or text not in read_text(file):
                out.append(f"{path}: the current identifier `{name}` is gone (`{text}`); it is not a retired name")
        return out

    def violations(self) -> list[str]:
        return self.new_names() + self.stale() + self.missing()


def load_debt(root: Path) -> dict[str, list[str]]:
    file = root / DEBT
    return json.loads(file.read_text()) if file.is_file() else {}


def dump_debt(debt: dict[str, list[str]]) -> str:
    """One file per line, so two changes to different files merge."""
    lines = [f"  {json.dumps(p)}: {json.dumps(sorted(s))}" for p, s in sorted(debt.items())]
    return "{\n" + ",\n".join(lines) + "\n}\n" if lines else "{}\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Refuses retired product names and requires the current ones.")
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--shrink", action="store_true", help="drop the debt entries whose name is gone; adds none")
    args = parser.parse_args(argv)
    root = Path(os.path.abspath(args.root))
    audit = Audit(root)
    if args.shrink:
        audit.debt = audit.remaining()
        (root / DEBT).write_text(dump_debt(audit.debt))
    problems = audit.violations()
    for problem in problems:
        print(problem, file=sys.stderr)
    symbols = sum(map(len, audit.debt.values()))
    print(f"naming audit: {len(audit.paths)} files, {len(problems)} violations, "
          f"debt {symbols} symbols in {len(audit.debt)} files, {len(audit.required)} current identifiers required")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
