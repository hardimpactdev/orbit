#!/usr/bin/env python3
"""The Gateway's one operation inventory: every Hub operation, joined from the sources that already own it.

    python3 contracts/gateway_inventory.py check [--catalogue FILE] [--require-callers] [--root DIR] [--document FILE]
    python3 contracts/gateway_inventory.py report [--catalogue FILE] [--json OUT|-] [...]
    python3 contracts/gateway_inventory.py counts [--catalogue FILE] [...]

No route is authored here. Each fact comes from its owner:

- method, path and operationId of each documented operation: `docs/openapi.json`;
- method, path, name, MCP tool, extension switch, peer, audit, access scope, admission and idempotency of each
  registered route: the real router's catalogue, which `orbit-gateway`'s test
  `api::tests::route_inventory_tests::registered_routes_export_with_admission_and_idempotency` writes to
  `$ORBIT_ROUTE_EXPORT` (`--catalogue`);
- the registering crate and line: the `crates/*/src` call that names the operation;
- the contract owner: `contracts/hub-shared-operations` (defined in Rust, shared with Conn), `contracts/hub-operations`
  (defined in Rust, the Hub's own), Conn's
  `conn-gateway-api/operations.txt` (generated) and the TypeScript bridge's allowlist;
- Swamp evidence: `swamp/proof/*/*.cases.yaml`, read with the proof runner's own loader;
- callers: `contracts/gateway-inventory/callers.py` (`validate(root, document)`), owned by the callers' inventory;
- the historical release 2214 list: `conn-gateway-api/tests/release-2214.txt`, kept apart from active coverage.

`contracts/gateway-inventory/inventory.json` holds only what has no other owner: the routes admitted without a
peer, the non-API routes, the test probe switches, the parameter-name aliases, which fixture covers which
operation and who retires each historical gap. Every entry there is checked against the sources above.

Exit codes: 0 ok, 1 inventory problems (each printed as one `FAIL ...` line), 2 unreadable input or usage.
"""

from __future__ import annotations

import argparse
import collections
import importlib.util
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
API_CRATE = "conn/apps/server/crates/conn-gateway-api"
DATA = "contracts/gateway-inventory/inventory.json"
CALLERS = "contracts/gateway-inventory/callers.py"
SHARED_OPERATIONS = "contracts/hub-shared-operations/src"
HUB_OPERATIONS = "contracts/hub-operations/src"
# Where each operation defined in Rust lives, and the owner the inventory names for it.
RUST_OPERATIONS = ((SHARED_OPERATIONS, "orbit:gateway-operations"), (HUB_OPERATIONS, "orbit:hub-operations"))
TYPESCRIPT_EXPORT = "contracts/typescript/export.mjs"
HISTORICAL = f"{API_CRATE}/tests/release-2214.txt"
CATALOGUE_SCHEMA = "orbit-gateway-routes/1"
INVENTORY_SCHEMA = "orbit-gateway-inventory/1"
API_PREFIX = "/api/v1/"
METHODS = ("get", "post", "put", "patch", "delete")
HISTORICAL_COUNT = 46


class InputError(Exception):
    """An input cannot be read: exit 2, never a pass or an ordinary failure."""


def shape(path: str) -> str:
    """`/api/v1/nodes/{node}` -> `/api/v1/nodes/{}`: routes match by shape, never by parameter name."""
    return "/".join("{}" if s.startswith("{") and s.endswith("}") else s for s in path.split("/"))


def parameter_renames(documented_path: str, registered_path: str) -> list[tuple[str, str]]:
    """The (documented, registered) parameter names that differ between two paths of one shape."""
    return [(d[1:-1], r[1:-1]) for d, r in zip(documented_path.split("/"), registered_path.split("/")) if d != r]


def read_json(path: Path) -> dict:
    try:
        return json.loads(path.read_text())
    except (OSError, ValueError) as error:
        raise InputError(f"cannot read {path}: {error}") from error


def rel(root: Path, path: Path) -> str:
    try:
        return str(path.resolve().relative_to(root.resolve()))
    except ValueError:
        return str(path)


# --- documented ------------------------------------------------------------------------------------------------


def documented(doc: dict, problems: list[str]) -> list[dict]:
    ops, by_id, by_shape = [], {}, {}
    for path, item in sorted(doc.get("paths", {}).items()):
        for method, op in sorted(item.items()):
            if method not in METHODS or not isinstance(op, dict):
                continue
            op_id = op.get("operationId")
            entry = {"id": op_id, "method": method.upper(), "path": path, "path_shape": shape(path),
                     "http_only_published": op.get("x-orbit-http-only")}
            if not op_id:
                problems.append(f"documented without an operationId: {entry['method']} {path}")
                continue
            if op_id in by_id:
                problems.append(f"operationId documented twice: {op_id} ({by_id[op_id]} and {entry['method']} {path})")
            by_id[op_id] = f"{entry['method']} {path}"
            key = (entry["method"], entry["path_shape"])
            if key in by_shape:
                problems.append(f"documented twice: {entry['method']} {entry['path_shape']} ({by_shape[key]}, {op_id})")
            by_shape[key] = op_id
            ops.append(entry)
    return ops


# --- source registrations ---------------------------------------------------------------------------------------

REGISTER = re.compile(
    r"\.(get|post|put|patch|delete|peer_get|private_route_authorization)\(\s*(\"[^\"]+\"|[A-Z][A-Z0-9_]*)\s*,", re.S)
DEFINED = re.compile(r"\.defined\(\s*&\s*(?:[a-z_]+::)*([a-z_]+)::OPERATION\b", re.S)
CONST = re.compile(r"\bconst\s+([A-Z][A-Z0-9_]*)\s*:\s*&str\s*=\s*\"([^\"]+)\"")
ALIAS = re.compile(r"\b([a-z_]+)\s+as\s+([a-z_]+)\b")
SELF_ALIAS = re.compile(r"\b([a-z_]+)::\{\s*self\s+as\s+([a-z_]+)\b")
TEST_MODULE = re.compile(r"#\[cfg\(test\)\]\s*(?:pub(?:\(crate\))?\s+)?mod\s+\w+\s*\{")
DEFINITION_NAME = re.compile(r'\bname:\s*"([^"]+)"')
OPERATION_ID = re.compile(r'\boperation_id:\s*"([^"]+)"')
NAME = re.compile(r"^[a-z][a-z0-9-]*(?::[a-z0-9-]+)*$")


def definitions(root: Path, source: str) -> dict[str, str]:
    """Module name (`instance_wake`) -> operation id (`instance-wake`) for each definition in Rust under `source`."""
    out = {}
    for path in sorted((root / source).rglob("*.rs")):
        text = path.read_text()
        ids = OPERATION_ID.findall(text)
        if len(ids) == 1:
            out[path.stem] = ids[0]
    return out


def shared_definitions(root: Path) -> dict[str, str]:
    """The definitions Conn shares (`orbit-hub-shared-operations`): the only ones a Conn `contract` may name."""
    return definitions(root, SHARED_OPERATIONS)


def rust_owners(root: Path) -> dict[str, str]:
    """Operation id -> its owner, for every operation defined in Rust in either contract crate."""
    return {op_id: owner for source, owner in RUST_OPERATIONS for op_id in definitions(root, source).values()}


def registrations(root: Path, problems: list[str]) -> dict[str, dict]:
    """Operation id -> where a `crates/*/src` route call registers it. Inline test modules register nothing."""
    defined = {module: op_id for source, _ in RUST_OPERATIONS for module, op_id in definitions(root, source).items()}
    found: dict[str, list[dict]] = collections.defaultdict(list)
    for path in sorted((root / "crates").glob("*/src/**/*.rs")):
        if path.name.endswith("_tests.rs") or "/tests/" in str(path) or path.name == "testing.rs":
            continue
        text = path.read_text()
        inline_test = TEST_MODULE.search(text)
        body = text[:inline_test.start()] if inline_test else text
        consts = dict(CONST.findall(body))
        aliases = {alias: name for name, alias in ALIAS.findall(body) + SELF_ALIAS.findall(body)}
        crate = path.relative_to(root / "crates").parts[0]
        hits = []
        for m in REGISTER.finditer(body):
            token = m.group(2)
            name = token.strip('"') if token.startswith('"') else consts.get(token)
            if name and NAME.match(name) and not name.startswith("/"):
                hits.append((m.start(), name.replace(":", "-")))
        for m in DEFINED.finditer(body):
            module = aliases.get(m.group(1), m.group(1))
            if module in defined:
                hits.append((m.start(), defined[module]))
            else:
                problems.append(f"source {rel(root, path)}: defined operation {m.group(1)} is not in {SHARED_OPERATIONS} "
                                f"or {HUB_OPERATIONS}")
        for start, op_id in hits:
            found[op_id].append({"crate": crate, "source": f"{rel(root, path)}:{body.count(chr(10), 0, start) + 1}"})
    out = {}
    for op_id, sites in sorted(found.items()):
        if len(sites) > 1:
            problems.append(f"source registers {op_id} twice: {', '.join(s['source'] for s in sites)}")
        out[op_id] = sites[0]
    return out


# --- Conn's lists and the historical fixture ---------------------------------------------------------------------


def conn_lists(root: Path, problems: list[str]) -> dict[str, dict]:
    """`operations.txt`: id -> {kind: generated|contract|unsupported, reason, gap}."""
    out = {}
    for line in (root / API_CRATE / "operations.txt").read_text().splitlines():
        body, _, comment = line.partition("#")
        words = body.split()
        if not words:
            continue
        if len(words) != (2 if words[0] in ("unsupported", "contract") else 1):
            problems.append(f"operations.txt: cannot read {line.strip()!r}")
            continue
        kind, op_id = (words[0], words[1]) if len(words) == 2 else ("generated", words[0])
        if op_id in out:
            problems.append(f"operations.txt lists {op_id} twice")
        reason = comment.strip()
        out[op_id] = {"kind": kind, "reason": reason if kind == "unsupported" else None,
                      "gap": kind == "unsupported" and reason.startswith("GAP:")}
    return out


def historical(root: Path, problems: list[str]) -> list[dict]:
    """`tests/release-2214.txt`: `<id> <METHOD> <path>` for each of release 2214's 46 operations."""
    path = root / HISTORICAL
    try:
        lines = path.read_text().splitlines()
    except OSError as error:
        raise InputError(f"cannot read {HISTORICAL}: {error}") from error
    out = []
    for line in lines:
        words = line.split("#", 1)[0].split()
        if not words:
            continue
        if len(words) != 3 or words[1] not in {m.upper() for m in METHODS} or not words[2].startswith(API_PREFIX):
            problems.append(f"{HISTORICAL}: cannot read {line.strip()!r}")
            continue
        out.append({"id": words[0], "method": words[1], "path": words[2]})
    ids = [h["id"] for h in out]
    if len(ids) != HISTORICAL_COUNT or len(set(ids)) != len(ids) or ids != sorted(ids):
        problems.append(f"{HISTORICAL}: release 2214 had {HISTORICAL_COUNT} sorted unique ids, the fixture has "
                        f"{len(ids)} ({len(set(ids))} unique)")
    return out


def typescript_eligible(root: Path) -> set[str]:
    m = re.search(r"const ELIGIBLE = \[([^\]]*)\]", (root / TYPESCRIPT_EXPORT).read_text())
    return set(re.findall(r'"([^"]+)"', m.group(1))) if m else set()


# --- Swamp evidence ----------------------------------------------------------------------------------------------


def swamp_evidence(root: Path, ops: list[dict], problems: list[str]) -> dict:
    """Which proof file declares each operation and which files exercise it in act or expect, read with the Swamp
    runner's own loader and matched as `runner.py validate` matches (its summary must agree)."""
    sys.path.insert(0, str(root / "swamp/proof/runner"))
    try:
        import runner  # noqa: PLC0415 - the runner's directory is only importable here
    except ImportError as error:
        raise InputError(f"cannot load the Swamp runner (needs PyYAML): {error}") from error
    finally:
        sys.path.pop(0)
    spec = runner.spec_module
    proof_root, batches = root / "swamp/proof", root / "swamp/proof/batches.yaml"
    declared, exercised = {}, collections.defaultdict(set)
    endpoints = [(op, re.compile("^" + re.sub(r"\{[^}]+\}", "[^/]+", op["path"]) + "$")) for op in ops]
    by_id = {op["id"]: op for op in ops}
    suites = list(runner.load_suite(proof_root, batches))
    for path, loaded, _ in suites:
        name = rel(root, path)
        for command in loaded.all_commands:
            declared[command.replace(":", "-")] = name
        for case in loaded.cases:
            for section, items in [("act", s.act) for s in case.stages] + [("expect", s.expect) for s in case.stages]:
                for step in items:
                    if step.name == "api":
                        method = str(step.args.get("method", "GET")).upper()
                        raw = str(step.args.get("path", ""))
                        norm = raw if raw.startswith("/") else API_PREFIX + raw
                        norm = re.sub(r"\$\{[^}]+\}", "PLACEHOLDER", norm.split("?")[0])
                        for op, rx in endpoints:
                            if op["method"] == method and rx.match(norm):
                                exercised[op["id"]].add(name)
                    elif step.name == "mcp" and step.args.get("tool") in by_id:
                        exercised[step.args["tool"]].add(name)
                    elif step.name in ("mcp", "mcp_list") and "mcp-tools" in by_id:
                        exercised["mcp-tools"].add(name)
    mine = {"operations": len(ops), "declared": sum(o["id"] in declared for o in ops),
            "exercised": sum(bool(exercised[o["id"]]) for o in ops)}
    try:
        summary = runner.validate_loaded_suite(proof_root, batches, root / "docs/openapi.json", suites)["openapi"]
    except spec.SpecError as error:
        problems.append(f"swamp: runner.py validate fails: {str(error).splitlines()[0]}")
    else:
        if summary != mine:
            problems.append(f"swamp: runner.py validate counts {summary}, the inventory counts {mine}")
    return {"declared": declared, "exercised": {k: sorted(v) for k, v in exercised.items()}}


# --- the join ----------------------------------------------------------------------------------------------------


def load_catalogue(path: Path, problems: list[str]) -> list[dict]:
    doc = read_json(path)
    if doc.get("schema") != CATALOGUE_SCHEMA or not isinstance(doc.get("routes"), list):
        raise InputError(f"{path}: not a {CATALOGUE_SCHEMA} catalogue")
    keys = {"name", "id", "method", "path", "tool", "extension", "peer", "audit", "test_only", "tool_input",
            "admission", "access", "idempotency"}
    seen, ids = {}, {}
    for route in doc["routes"]:
        if not isinstance(route, dict) or set(route) != keys:
            raise InputError(f"{path}: a route has keys {sorted(route) if isinstance(route, dict) else route!r}")
        key = (route["method"], shape(route["path"]))
        if key in seen:
            problems.append(f"registered twice: {route['method']} {shape(route['path'])} ({seen[key]}, {route['id']})")
        seen[key] = route["id"]
        if route["id"] in ids:
            problems.append(f"registered id twice: {route['id']} ({ids[route['id']]}, {route['method']} {route['path']})")
        ids[route["id"]] = f"{route['method']} {route['path']}"
    return doc["routes"]


def load_callers(root: Path):
    path = root / CALLERS
    if not path.is_file():
        return None
    spec = importlib.util.spec_from_file_location("gateway_inventory_callers", path)
    module = importlib.util.module_from_spec(spec)
    try:
        spec.loader.exec_module(module)
    except Exception as error:  # noqa: BLE001 - any import failure is an unreadable input
        raise InputError(f"cannot load {CALLERS}: {error}") from error
    if not callable(getattr(module, "validate", None)):
        raise InputError(f"{CALLERS} has no validate(root, document)")
    return module


def build(root: Path, document: Path, catalogue: Path | None, require_callers: bool,
          swamp=swamp_evidence) -> tuple[dict, list[str]]:
    """The joined inventory and its problems. `swamp` reads the proof evidence (tests pass a stand-in)."""
    problems: list[str] = []
    data = read_json(root / DATA)
    doc_ops = documented(read_json(document), problems)
    doc_by_shape = {(o["method"], o["path_shape"]): o for o in doc_ops}
    doc_ids = {o["id"] for o in doc_ops}
    sources = registrations(root, problems)
    listed = conn_lists(root, problems)
    history = historical(root, problems)
    shared = set(shared_definitions(root).values())
    owners = rust_owners(root)
    typescript = typescript_eligible(root)
    probes = data.get("test_probes", {})
    non_api = data.get("non_api", {})
    aliases = {(a["documented"], a["registered"]): set(a["ids"]) for a in data.get("parameter_aliases", [])}

    # Every documented operation has one registration in source, and every registration in source is documented or
    # belongs to a test probe.
    for op in doc_ops:
        if op["id"] not in sources:
            problems.append(f"source registers no route for {op['method']} {op['path']} ({op['id']})")
    probe_crates = {f"ext-{slug}" for slug in probes}
    for op_id, site in sources.items():
        if op_id not in doc_ids and site["crate"] not in probe_crates:
            problems.append(f"source registers {op_id} at {site['source']}, which docs/openapi.json does not document")

    routes = load_catalogue(catalogue, problems) if catalogue else None
    by_shape = {(r["method"], shape(r["path"])): r for r in routes or []}
    used_aliases = set()
    ops = []
    for op in doc_ops:
        route = by_shape.get((op["method"], op["path_shape"]))
        site = sources.get(op["id"], {})
        entry = dict(op)
        entry["class"] = "api" if op["path"].startswith(API_PREFIX) else "non-api"
        entry["support"] = "served"
        entry["registered"] = None if routes is None else route is not None
        entry["producer"] = {"crate": site.get("crate"), "source": site.get("source"),
                             "kind": "extension" if (site.get("crate") or "").startswith("ext-") else "core",
                             "extension": None}
        entry["contract"] = {
            "owner": owners.get(op["id"], "orbit:openapi"),
            "consumers": sorted(
                (["conn-gateway-api:" + listed[op["id"]]["kind"]] if op["id"] in listed else [])
                + (["typescript-bridge"] if op["id"] in typescript else [])),
        }
        if routes is not None and route is None:
            problems.append(f"documented but not registered: {op['method']} {op['path']} ({op['id']})")
        if route is not None:
            if route["id"] != op["id"]:
                problems.append(f"id differs: {op['method']} {op['path']} documented {op['id']}, registered {route['id']}")
            if route["path"] != op["path"]:
                renames = parameter_renames(op["path"], route["path"])
                unlisted = [f"{{{d}}} -> {{{r}}}" for d, r in renames if op["id"] not in aliases.get((d, r), ())]
                if unlisted:
                    problems.append(f"parameter names differ without an alias: {op['method']} documented {op['path']}, "
                                    f"registered {route['path']} ({op['id']}: {', '.join(unlisted)})")
                used_aliases.update((d, r, op["id"]) for d, r in renames)
                entry["registered_path"] = route["path"]
            if route["test_only"]:
                problems.append(f"test probe documented: {op['method']} {op['path']} ({op['id']})")
            entry["producer"]["extension"] = route["extension"]
            entry["producer"]["kind"] = "extension" if route["extension"] else "core"
            crate = entry["producer"]["crate"] or ""
            if (route["extension"] and crate != f"ext-{route['extension']}") or (
                    not route["extension"] and crate.startswith("ext-")):
                problems.append(f"extension differs: {op['id']} registered under switch {route['extension']}, "
                                f"in crate {entry['producer']['crate']}")
            for key in ("name", "tool", "peer", "audit", "access", "admission", "idempotency", "tool_input"):
                entry[key] = route[key]
            if op["http_only_published"] is not None and op["http_only_published"] == route["tool"]:
                problems.append(f"MCP tool differs: {op['id']} publishes x-orbit-http-only {op['http_only_published']}, "
                                f"registered tool {route['tool']}")
            if route["idempotency"] is not None and op["method"] == "GET":
                problems.append(f"idempotency on a read: {op['method']} {op['path']} ({op['id']})")
        ops.append(entry)
    listed_aliases = {(d, r, op_id) for (d, r), op_ids in aliases.items() for op_id in op_ids}
    for d, r, op_id in sorted(listed_aliases - used_aliases) if routes is not None else []:
        problems.append(f"alias no longer needed: {{{d}}} -> {{{r}}} for {op_id}")

    test_probes = []
    for route in routes or []:
        key = (route["method"], shape(route["path"]))
        if key in doc_by_shape:
            continue
        if route["test_only"]:
            if route["extension"] not in probes:
                problems.append(f"test-only route outside the listed probes: {route['method']} {route['path']}")
            test_probes.append({"id": route["id"], "method": route["method"], "path": route["path"],
                                "path_shape": shape(route["path"]), "class": "test-probe", "support": "test-only",
                                "extension": route["extension"], "tool": route["tool"]})
        else:
            problems.append(f"registered but not documented: {route['method']} {route['path']} ({route['id']})")
    if routes is not None:
        for slug in sorted(set(probes) - {p["extension"] for p in test_probes}):
            problems.append(f"listed test probe registers nothing: {slug}")

    # Non-API routes and routes admitted without a peer are listed by hand, so a new one is a decision.
    actual_non_api = {o["id"] for o in ops if o["class"] == "non-api"}
    for op_id in sorted(actual_non_api ^ set(non_api)):
        problems.append(f"non-API route {'not listed' if op_id in actual_non_api else 'listed but not served'}: {op_id}")
    open_listed = data.get("open_admission", {})
    if routes is not None:
        actual_open = {o["id"] for o in ops if o.get("admission") == "open"}
        for op_id in sorted(actual_open - set(open_listed)):
            problems.append(f"admitted without a peer but not listed: {op_id}")
        for op_id in sorted(set(open_listed) - actual_open):
            problems.append(f"listed as admitted without a peer but refuses one: {op_id}")
    else:
        for op_id in sorted(set(open_listed) - doc_ids):
            problems.append(f"listed as admitted without a peer but not documented: {op_id}")

    # Fixtures name files that exist and operations that are documented.
    fixtures = collections.defaultdict(list)
    for fixture, op_ids in sorted(data.get("fixtures", {}).items()):
        if not (root / fixture).is_file():
            problems.append(f"fixture missing: {fixture}")
        for op_id in op_ids:
            if op_id not in doc_ids:
                problems.append(f"fixture {fixture} names {op_id}, which is not documented")
            fixtures[op_id].append(fixture)

    swamp = swamp(root, doc_ops, problems)
    for entry in ops:
        if entry["id"] not in swamp["declared"]:
            problems.append(f"swamp: no proof file declares {entry['id']}")
        elif not swamp["exercised"].get(entry["id"]):
            problems.append(f"swamp: no case exercises {entry['id']} in act or expect")
        entry["evidence"] = {"swamp_declared": swamp["declared"].get(entry["id"]),
                             "swamp_exercised": swamp["exercised"].get(entry["id"], []),
                             "fixtures": fixtures.get(entry["id"], [])}

    # The historical list stays its own regression fixture: it is joined, never counted as coverage.
    retire = data.get("retirement", {})
    hist_ids = {h["id"] for h in history}
    # New generated consumers can postdate the fixture. They must name a served operation.
    added = {op_id for op_id in listed.keys() - hist_ids
             if listed[op_id]["kind"] == "generated" and op_id in doc_ids}
    for op_id in sorted((set(listed) - added) ^ hist_ids):
        problems.append(f"operations.txt and {HISTORICAL} differ on {op_id}")
    hist = []
    for h in history:
        entry = dict(h)
        decision = listed.get(h["id"], {})
        entry.update({"kind": decision.get("kind"), "reason": decision.get("reason"), "gap": decision.get("gap", False),
                      "served": h["id"] in doc_ids, "retirement": retire.get(h["id"])})
        if decision.get("kind") == "unsupported" and entry["served"]:
            problems.append(f"unsupported but served: {h['id']}")
        if decision.get("kind") in ("generated", "contract") and not entry["served"]:
            problems.append(f"{decision['kind']} but not served: {h['id']}")
        if decision.get("kind") == "contract" and h["id"] not in shared:
            problems.append(f"contract but not defined in {SHARED_OPERATIONS}: {h['id']}")
        if entry["gap"] != (h["id"] in retire):
            problems.append(f"historical {h['id']}: a GAP needs a retirement owner and only a GAP has one")
        elif entry["gap"] and not (root / retire[h["id"]].get("caller", "")).is_file():
            problems.append(f"historical {h['id']}: retirement caller {retire[h['id']].get('caller')} does not exist")
        hist.append(entry)

    inventory = {"schema": INVENTORY_SCHEMA, "catalogue": rel(root, catalogue) if catalogue else None,
                 "operations": ops, "test_probes": test_probes, "historical": hist}

    callers = load_callers(root)
    if callers is None:
        inventory["callers"] = "not joined"
        if require_callers:
            problems.append(f"callers: {CALLERS} is missing")
    else:
        inventory["callers"] = CALLERS
        join_callers(root, inventory, callers, problems, data.get("open_admission", {}))
    inventory["counts"] = counts(inventory)
    return inventory, problems


# --- callers -----------------------------------------------------------------------------------------------------
#
# callers.py reads source, not traffic: each record is one call site (or one allowlist arm), with what callers.json
# says of it. The join keeps that evidence per use and never turns "no in-tree call" into "unused".

# Kept from each call record. `problems` alone becomes FAIL lines.
USE_KEYS = ("client", "consumer", "source", "kind", "status", "scope", "contract_owner", "fixture", "note",
            "retirement", "method", "path")
# callers.json statuses of a call in shipped code. `test-only` code never leaves its tests.
SHIPPED = ("supported", "retirement-candidate", "deferred", "repair")
GAPS = ("retirement-candidate", "deferred", "repair", "test-only")
RUNTIME = "not measured: a static source scan; no live telemetry"
PANEL_BRIDGE = "proxy-capability"


def product(source: str | None) -> str:
    """The product whose tree holds a call: `conn/...` is Conn; any other path is one of Orbit's own clients."""
    return "conn" if (source or "").startswith("conn/") else "orbit"


def use_of(call: dict) -> str:
    """`declared`: an allowlist arm, a permission and not a call. `shipped`: a call site in shipped code (served or
    not). `test-only`: code that only tests run."""
    if call.get("kind") == "allowlist":
        return "declared"
    return "shipped" if call.get("status") in SHIPPED else "test-only"


def use_record(call: dict) -> dict:
    record = {k: call.get(k) for k in USE_KEYS}
    record.update(id=call["id"], product=product(call["source"]), use=use_of(call))
    return record


def join_callers(root: Path, inventory: dict, module, problems: list[str], open_admission: dict) -> None:
    current = {o["id"]: o for o in inventory["operations"]}
    past = {h["id"]: h for h in inventory["historical"]}
    for entry in list(current.values()) + list(past.values()):
        entry["callers"] = []
    inventory["unserved_calls"] = []
    try:
        combined = getattr(module, "validate_with_non_calls", None)
        if callable(combined):
            calls, other = combined(root, inventory)
        else:
            calls = module.validate(root, inventory)
            other = None
    except Exception as error:  # noqa: BLE001 - a crash in the joined module is an unreadable input
        raise InputError(f"{CALLERS} validate failed: {type(error).__name__}: {error}") from error
    if not isinstance(calls, list):
        raise InputError(f"{CALLERS} validate returned {type(calls).__name__}, not a list")
    classified = []
    for call in calls:
        if not isinstance(call, dict) or not {"id", "method", "path", "client", "source", "problems"} <= set(call):
            raise InputError(f"{CALLERS} returned a call without id, method, path, client, source and problems: {call!r}")
        where = f"{call['client']} {call['method']} {call['path']} at {call['source']}"
        problems += [f"caller {where}: {p}" for p in call["problems"]]
        if call["problems"]:
            continue
        target = current.get(call["id"]) or past.get(call["id"])
        if call["id"] is None:
            # A call with no operationId anywhere, which callers.json classifies (a gap with its own decision).
            inventory["unserved_calls"].append(use_record(call))
        elif target is None:
            problems.append(f"caller {where}: calls {call['id']}, which the inventory does not know")
        else:
            record = use_record(call)
            if call["id"] not in current:
                # A release 2214 id: inventory.json names the owner, operations.txt the GAP reason.
                record["retirement"] = {**(record["retirement"] or {}), "reason": past[call["id"]]["reason"]}
            target["callers"].append(record)
            if call["id"] not in current and not past[call["id"]]["gap"]:
                problems.append(f"caller {where}: calls unsupported {call['id']}, which operations.txt does not mark GAP")
    if other is None:
        other = non_calls(root, inventory, module)
    inventory["classified_non_calls"] = None if other is None else [
        {k: o.get(k) for k in ("client", "source", "kind", "status", "scope", "note", "retirement")}
        for o in other if not o.get("problems")
    ]
    bridges = [c["source"] for c in inventory["classified_non_calls"] or [] if c["status"] == PANEL_BRIDGE]
    inventory["panel_bridge"] = bridges
    for entry in current.values():
        entry["use"] = operation_use(entry, open_admission, bool(bridges))


def non_calls(root: Path, inventory: dict, module) -> list[dict] | None:
    """callers.json's classified non-calls (an inactive sender, a test-only helper, a panel bridge grant, a fixture
    transport), through callers.py's `inventory(root, document)`; None when it has none. A broken classification
    already failed through `validate`."""
    full = getattr(module, "inventory", None)
    if not callable(full):
        return None
    try:
        _, other, _ = full(root, inventory)
    except Exception as error:  # noqa: BLE001 - a crash in the joined module is an unreadable input
        raise InputError(f"{CALLERS} inventory failed: {type(error).__name__}: {error}") from error
    return other


def operation_use(entry: dict, open_admission: dict, bridge: bool) -> dict:
    """What this tree shows of one served operation's use, and nothing it does not. `in_tree`: `shipped` (a call
    site in shipped Conn or Orbit code), `declared` (an allowlist arm or a Conn contract consumer, no call site),
    `test-only`, or `none`. `outside_tree` names how a client this tree does not hold reaches it (an operator's
    HTTP client, an MCP client, a panel): that use is unknown, never absent. `exercised_by` is Swamp proof
    evidence, not use."""
    callers = entry.get("callers", [])
    uses = {c["use"] for c in callers}
    consumers = entry["contract"]["consumers"]
    if "shipped" in uses:
        in_tree = "shipped"
    elif "declared" in uses or consumers:
        in_tree = "declared"
    elif "test-only" in uses:
        in_tree = "test-only"
    else:
        in_tree = "none"
    shipped = [c for c in callers if c["use"] == "shipped"]
    if entry["id"] in open_admission:
        outside = [f"http without a peer: {open_admission[entry['id']]}"]
    else:
        outside = [f"http: a WireGuard peer the router admits (access {entry.get('access') or 'n/a without --catalogue'})"]
    if entry.get("tool") is True:
        outside.append("mcp: a tool on /mcp")
    if entry["class"] == "api" and bridge:
        outside.append("panel: an api.send panel may forward it (inventory panel_bridge)")
    return {
        "in_tree": in_tree,
        "products": sorted({c["product"] for c in shipped}),
        "scopes": sorted({c["scope"] for c in shipped if c.get("scope")}),
        "clients": sorted({c["client"] for c in shipped}),
        "declared_by": sorted({c["client"] for c in callers if c["use"] == "declared"} | set(consumers)),
        "tested_only_by": sorted({c["client"] for c in callers if c["use"] == "test-only"}),
        "exercised_by": entry["evidence"]["swamp_exercised"],
        "outside_tree": outside,
        "runtime": RUNTIME,
    }


def caller_counts(inventory: dict) -> dict | None:
    """The joined callers' counts, by use: shipped, declared and test-only kept apart, unserved calls by status."""
    if inventory.get("callers") == "not joined":
        return None
    ops = inventory["operations"]
    shipped = [o for o in ops if o["use"]["in_tree"] == "shipped"]
    conn = [o for o in shipped if "conn" in o["use"]["products"]]
    orbit = [o for o in shipped if "orbit" in o["use"]["products"]]
    unserved = [c for h in inventory["historical"] for c in h.get("callers", [])] + inventory["unserved_calls"]
    by_status = collections.Counter(c["status"] for c in unserved)
    non_calls = inventory.get("classified_non_calls") or []
    return {
        "shipped_ids": len(shipped),
        "conn_ids": len(conn),
        "orbit_ids": len(orbit),
        "orbit_local_ids": sum("local" in o["use"]["scopes"] for o in orbit),
        "declared_only_ids": sum(o["use"]["in_tree"] == "declared" for o in ops),
        "test_only_ids": sum(o["use"]["in_tree"] == "test-only" for o in ops),
        "no_in_tree_client_ids": sum(o["use"]["in_tree"] == "none" for o in ops),
        "no_in_tree_client_mcp": (sum(o["use"]["in_tree"] == "none" and o.get("tool") is True for o in ops)
                                  if any(o.get("registered") is not None for o in ops) else None),
        "no_in_tree_client_swamp": sum(o["use"]["in_tree"] == "none" and bool(o["use"]["exercised_by"]) for o in ops),
        "allowlist_arms": sum(c["use"] == "declared" for o in ops for c in o["callers"]),
        "unserved": {s: by_status.get(s, 0) for s in GAPS},
        "unserved_historical_gap": sum(c["id"] is not None and c["status"] == "retirement-candidate" for c in unserved),
        "unserved_without_id": dict(sorted(collections.Counter(c["status"] for c in inventory["unserved_calls"]).items())),
        "non_calls": dict(sorted(collections.Counter(c["status"] for c in non_calls).items())),
    }


def counts(inventory: dict) -> dict:
    ops = inventory["operations"]
    known = [o for o in ops if o.get("registered") is not None]
    return {
        "documented": len(ops),
        "paths": len({o["path"] for o in ops}),
        "api": sum(o["class"] == "api" for o in ops),
        "non_api": sum(o["class"] == "non-api" for o in ops),
        "registered": sum(bool(o["registered"]) for o in known) if known else None,
        "extension": sum(o["producer"]["kind"] == "extension" for o in ops),
        "extensions": dict(sorted(collections.Counter(o["producer"]["extension"] or o["producer"]["crate"][4:]
                                                       for o in ops if o["producer"]["kind"] == "extension").items())),
        "tool": sum(o.get("tool") is True for o in ops) if known else None,
        "http_only": sum(o.get("tool") is False for o in ops) if known else None,
        "idempotent": sum(o.get("idempotency") is not None for o in ops) if known else None,
        "open_admission": sum(o.get("admission") == "open" for o in ops) if known else None,
        "peer_routes": sum(o.get("peer") is True for o in ops) if known else None,
        "unaudited": sum(o.get("audit") is False for o in ops) if known else None,
        "aliased": sum("registered_path" in o for o in ops),
        "defined_in_rust": sum(o["contract"]["owner"] in {owner for _, owner in RUST_OPERATIONS} for o in ops),
        "conn_consumed": sum(bool(o["contract"]["consumers"]) for o in ops),
        "swamp_exercised": sum(bool(o["evidence"]["swamp_exercised"]) for o in ops),
        "fixture_covered": sum(bool(o["evidence"]["fixtures"]) for o in ops),
        "test_probes": len(inventory["test_probes"]),
        "callers": caller_counts(inventory),
        "historical": len(inventory["historical"]),
        "historical_unsupported": sum(h["kind"] == "unsupported" for h in inventory["historical"]),
        "historical_gap": sum(h["gap"] for h in inventory["historical"]),
    }


def summary_lines(inventory: dict) -> list[str]:
    c = inventory["counts"]
    unknown = "n/a (no --catalogue)"
    show = lambda v: unknown if v is None else v  # noqa: E731
    lines = [
        f"inventory: {c['documented']} documented operations over {c['paths']} paths ({c['api']} API, "
        f"{c['non_api']} non-API), {c['extension']} from extensions, {c['defined_in_rust']} defined in Rust",
        f"   router: registered {show(c['registered'])}; MCP tools {show(c['tool'])}, HTTP only {show(c['http_only'])}; "
        f"idempotent {show(c['idempotent'])}; admitted without a peer {show(c['open_admission'])}; "
        f"peer routes {show(c['peer_routes'])}; unaudited {show(c['unaudited'])}; aliased paths {c['aliased']}; "
        f"test probes {c['test_probes']}",
        f"   evidence: Swamp exercised {c['swamp_exercised']}/{c['documented']}; shared fixtures {c['fixture_covered']}; "
        f"Conn contracts {c['conn_consumed']}",
        f"   historical (release 2214, not coverage): {c['historical']} ids, {c['historical_unsupported']} unsupported, "
        f"{c['historical_gap']} GAP",
        "   extensions: " + ", ".join(f"{k} {v}" for k, v in c["extensions"].items()),
    ]
    return lines + caller_lines(inventory)


def caller_lines(inventory: dict) -> list[str]:
    """The callers' half of the summary: source evidence only, each unserved call with its owner."""
    k = inventory["counts"]["callers"]
    if k is None:
        return ["   callers: not joined"]
    unserved = k["unserved"]
    lines = [
        f"   callers ({RUNTIME}): {k['shipped_ids']} served ids called from shipped code: Conn {k['conn_ids']}, "
        f"Orbit's own clients {k['orbit_ids']} ({k['orbit_local_ids']} on a nested fleet's local Gateway); "
        f"declared only (a generated client or an allowlist arm, no call site) {k['declared_only_ids']}; test-only {k['test_only_ids']}; conn-orbit allowlist arms "
        f"{k['allowlist_arms']}",
        f"   no in-tree client: {k['no_in_tree_client_ids']} served ids ({show_none(k['no_in_tree_client_mcp'])} of them "
        f"MCP tools, {k['no_in_tree_client_swamp']} exercised by Swamp proofs); operators' HTTP and MCP clients and "
        f"api.send panels reach them outside this tree: use unknown, not disuse",
        f"   calls to no served operation: retirement candidates {unserved['retirement-candidate']} "
        f"({k['unserved_historical_gap']} release 2214 GAP ids), deferred {unserved['deferred']}, repair "
        f"{unserved['repair']}, test-only {unserved['test-only']} (never shipped); classified non-calls "
        + ", ".join(f"{s} {n}" for s, n in k["non_calls"].items()),
    ]
    rows = [c for h in inventory["historical"] for c in h.get("callers", [])] + inventory["unserved_calls"]
    order = {s: i for i, s in enumerate(GAPS)}
    for c in sorted(rows, key=lambda c: (order.get(c["status"], len(GAPS)), c["path"] or "", c["method"] or "")):
        owner = (c.get("retirement") or {}).get("owner", "no owner")
        lines.append(f"   {c['status']} {c['method']} {c['path']} ({c['id'] or 'no id'}): {c['client']} at "
                     f"{c['source']}; owner {owner}")
    return lines


def show_none(value):
    return "n/a (no --catalogue)" if value is None else value


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("command", choices=("check", "report", "counts"))
    ap.add_argument("--root", type=Path, default=ROOT, help="repository root (default: this checkout)")
    ap.add_argument("--document", type=Path, help="the OpenAPI document (default: <root>/docs/openapi.json)")
    ap.add_argument("--catalogue", type=Path, help="the router catalogue that $ORBIT_ROUTE_EXPORT received")
    ap.add_argument("--require-callers", action="store_true", help=f"fail when {CALLERS} is missing")
    ap.add_argument("--json", help="report: write the inventory to this file, or - for stdout")
    args = ap.parse_args(argv)
    root = args.root.resolve()
    try:
        inventory, problems = build(root, args.document or root / "docs/openapi.json", args.catalogue,
                                    args.require_callers)
    except InputError as error:
        print(f"ERROR {error}", file=sys.stderr)
        return 2
    if args.command == "report":
        text = json.dumps(inventory, indent=2, sort_keys=True) + "\n"
        if args.json in (None, "-"):
            sys.stdout.write(text)
        else:
            Path(args.json).write_text(text)
    if args.command != "report" or args.json not in (None, "-"):
        for line in summary_lines(inventory):
            print(line)
    for problem in problems:
        print(f"FAIL {problem}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
