#!/usr/bin/env python3
"""Every HTTP call Conn and Orbit's own clients make to the Orbit Hub, checked against source.

`callers.json` names each call site: the file, what the scanner sees there (method and path shape),
the Hub call or calls it makes, who owns it and its support status. This script scans the
source for Hub calls and fails when the two disagree:

- a call in source that no row covers (a new literal, a new relative join, a new allowlist arm, a
  call through a helper the inventory does not know);
- a row whose call is no longer in its file, or whose file now has more such sites than it names
  (one, unless the row gives a `count`);
- a row whose calls no longer match what the source derives (the toolbar's action words);
- a `supported` row whose route the Hub document does not serve, or a gap the document now
  serves;
- a gap without an owner and a concrete reason;
- a boundary that guards dynamic calls (the conn-orbit allowlist, thread_filings' one call) that
  changed shape;
- a classified non-call (the test-only panels helper) that became a call;
- a Conn request Hub does not serve that the `conn_client` block does not decide: a live gap
  call of a Conn client, or a release 2214 `unsupported` id that is no decision, no Conn Server
  entry and no GAP with a retirement. A decision is a served replacement (checked against
  docs/openapi.json and the call site) or a removal that is not adopted and that Nick decides. A
  replacement that drops fields names them in `lost`, which is a removal too.
  `callers.py conn_client` lists every such request.

`validate(root, document)` is the join the inventory (`contracts/hub_inventory.py`) calls. Run
on its own, the script builds that document from `docs/openapi.json`, release 2214's ids
(`conn-hub-api/tests/release-2214.txt`), operations.txt and inventory.json. See callers.md.
Standard library only, safe under `python3 -I`.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
DATA = Path("contracts/hub-inventory/callers.json")
OPENAPI = Path("docs/openapi.json")
OPERATIONS = Path("conn/apps/server/crates/conn-hub-api/operations.txt")
HISTORICAL = Path("conn/apps/server/crates/conn-hub-api/tests/release-2214.txt")
INVENTORY = Path("contracts/hub-inventory/inventory.json")

METHODS = ("GET", "POST", "PUT", "PATCH", "DELETE")
# A `helpers` value: the helper's method is the literal argument written before the path.
METHOD_ARGUMENT = "argument"
STATUSES = {
    # A call that runs in a shipped client and that the Hub serves.
    "supported",
    # A shipped call that the Hub does not serve, kept until its owner retires it.
    "retirement-candidate",
    # A shipped call kept on purpose for a later phase; not served.
    "deferred",
    # A shipped call that reaches the wrong route and must be repaired.
    "repair",
    # Code that would reach the Hub but never runs in a shipped client.
    "test-only",
    "fixture",
    # A capability that forwards a caller-chosen request below /api/v1 (no fixed route).
    "proxy-capability",
    # The base or join of a client whose calls are rows of their own (allowlist arms, call sites).
    "transport",
    # Text that names a Hub URL without calling it.
    "not-a-call",
}
GAP_STATUSES = {"retirement-candidate", "deferred", "repair", "test-only"}
CALL_STATUSES = {"supported"} | GAP_STATUSES
SCOPES = {"hub", "local"}
SUFFIXES = {".rs", ".swift", ".ts", ".tsx", ".mjs", ".js", ".sh", ".py", ".json", ""}
CAPABILITY = re.compile(r'CAPABILITY_API_SEND|"api\.send"')
SKIP_DIRS = {"node_modules", "target", "dist", ".git", "Generated", "build", ".build"}


# ─── Source scan ────────────────────────────────────────────────────────────

STRING = re.compile(r'"(?:[^"\\\n]|\\.)*"|`(?:[^`\\]|\\.)*`|\'(?:[^\'\\\n]|\\.)*\'')
METHOD_WORD = re.compile(
    r'"(GET|POST|PUT|PATCH|DELETE)"|Method::(GET|POST|PUT|PATCH|DELETE)\b'
    r'|HubMethod::(Get|Post|Put|Patch|Delete)\b'
)
HUB_REQUEST = re.compile(r"HubRequest::(get|post|put|patch|delete)\(\s*")
CONTRACT_REQUEST = re.compile(r"contract_request\(\s*&(\w+)::OPERATION|(HeldSessionFlow)::new\(")
ARM_FUNCTIONS = {"is_allowed_conn_method": "/api/v1/conn", "is_root_call": "/api/v1"}
RUST_KEYWORDS = {"match", "if", "while", "for", "return", "in", "move", "fn"}
ARM_METHOD = r"(?:Get|Post|Put|Patch|Delete)"
ARM = re.compile(r"\(\s*(" + ARM_METHOD + r"(?:\s*\|\s*" + ARM_METHOD + r")*)"
                 r"\s*,\s*Some\(\[([^\]]*)\]\)\s*,?\s*\)")
# A function declaration, for the function a site is in: Rust, Swift, JS/TS, and a JS arrow const.
DECLARATION = re.compile(r"\b(?:fn|func|function)\s+(\w+)"
                         r"|\b(?:const|let)\s+(\w+)\s*=\s*(?:async\s*)?\([^)]*\)\s*(?::[^=]*)?=>")
# Test-only code: `#[cfg(test)]` or `#[cfg(all(test, ...))]`, not `any(test, feature)`, which ships.
TEST_CFG = re.compile(r"#\[cfg\((?:test\)|all\(test\b)")
# `#[cfg(test)] mod x;`: a test module in a file of its own.
TEST_MODULE = re.compile(r"#\[cfg\((?:test|all\(test\b[^\]]*)\)\]\s*((?:#\[[^\]]*\]\s*)*)"
                         r"(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;")
# Swift: one `.appending(path:)`, `.appending(component:)` or `.appendingPathComponent()` of a chain.
SWIFT_JOIN = re.compile(r'\s*\.appending(?:PathComponent)?\(\s*(?:\w+:\s*)?(?:"([^"]*)"|[^)]*)\)')


def is_test_path(rel: str) -> bool:
    parts = rel.split("/")
    name = parts[-1]
    return (
        "tests" in parts[:-1]
        or "fixtures" in parts[:-1]
        or "ConnTests" in parts
        or "ConnUITests" in parts
        or "ui_tests" in parts
        or name.endswith(("_tests.rs", "_test.rs", "Tests.swift"))
        or ".test." in name
        or name.startswith("test_")
    )


def code_lines(text: str, rel: str, test_file: bool | None = None) -> list[tuple[int, str, bool]]:
    """(line number, code without comments, in test code) for each code line.

    Test code is a test path (or a file a `#[cfg(test)] mod x;` names, `test_file`), or in Rust an
    item under `#[cfg(test)]`: a block item until the `}` at its own indentation (rustfmt's
    layout), a one-line item (`mod x;`) for its line.
    """
    if test_file is None:
        test_file = is_test_path(rel)
    shell = rel.endswith((".sh", ".py")) or "." not in rel.split("/")[-1]
    out: list[tuple[int, str, bool]] = []
    pending = False
    test_close: str | None = None
    in_block = False
    for number, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if test_close is not None:
            if raw.rstrip() == test_close:
                test_close = None
            out.append((number, raw, True))
            continue
        if in_block:
            in_block = "*/" not in line
            continue
        if line.startswith("/*") and "*/" not in line:
            in_block = True
            continue
        if line.startswith(("//", "*", "/*")) or (shell and line.startswith("#")):
            continue
        code = strip_trailing_comment(raw, shell)
        in_test = test_file
        if rel.endswith(".rs"):
            if TEST_CFG.match(line):
                pending = True
            elif pending and line and not line.startswith("#["):
                pending = False
                in_test = True
                if code.rstrip().endswith("{"):
                    test_close = raw[: len(raw) - len(raw.lstrip())] + "}"
        out.append((number, code, in_test))
    return out


def strip_block_comments(text: str) -> str:
    """Rust `/* … */` comments blanked, wherever they start, keeping line breaks and strings.

    A string literal (`"…"`, with `\\` escapes) and a char literal (`'"'`) are copied as they are,
    so `"a/*b"` stays code. Used where a commented-out call must not count as one.
    """
    out: list[str] = []
    i, n, depth = 0, len(text), 0
    while i < n:
        c = text[i]
        if depth:
            if text.startswith("*/", i):
                depth -= 1
                i += 2
                out.append("  ")
            elif text.startswith("/*", i):
                depth += 1
                i += 2
                out.append("  ")
            else:
                out.append("\n" if c == "\n" else " ")
                i += 1
            continue
        if text.startswith("/*", i):
            depth, i = 1, i + 2
            out.append("  ")
            continue
        if c == "'" and i + 2 < n and text[i + 2] == "'":
            out.append(text[i:i + 3])
            i += 3
            continue
        if c == '"':
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            out.append(text[i:j + 1])
            i = j + 1
            continue
        out.append(c)
        i += 1
    return "".join(out)


def strip_trailing_comment(line: str, shell: bool) -> str:
    marker = " #" if shell else "//"
    cut, pos = len(line), 0
    while True:
        at = line.find(marker, pos)
        if at < 0:
            break
        # Only outside a string: an even number of double quotes before it.
        if line[:at].count('"') % 2 == 0 and not line[:at].rstrip().endswith(":"):
            cut = at
            break
        pos = at + 1
    return line[:cut]


def shape(path: str) -> str:
    """The path with every templated segment as `{}` and no query or fragment."""
    path = re.split(r"[?#\s,…'\"]", path, maxsplit=1)[0]
    segments = []
    for segment in path.split("/"):
        hole = re.search(r"[{$]|\\\(", segment)
        if hole and hole.start() > 0 and not re.search(r"[{}$]|\\\(", segment[: hole.start()]):
            # `v1{path}` or `managed{path}`: a literal prefix joined to a caller-chosen rest.
            segments += [segment[: hole.start()], "{}"]
        elif hole or "}" in segment:
            segments.append("{}")
        else:
            segments.append(segment)
    joined = "/".join(segments)
    return joined[:-1] if joined.endswith("/") and len(joined) > 1 else joined


def method_near(lines: list[tuple[int, str, bool]], index: int) -> str:
    """The HTTP method written on the call's line, else the nearest above, else below (3 lines)."""
    order = [index] + [index - d for d in (1, 2, 3)] + [index + d for d in (1, 2, 3)]
    for i in order:
        if 0 <= i < len(lines):
            found = METHOD_WORD.search(lines[i][1])
            if found:
                return next(g for g in found.groups() if g).upper()
    return "?"


def curl_method(lines: list[tuple[int, str, bool]], index: int) -> str | None:
    """The method of the `curl` command (with its `\\` continuations) the line belongs to: `-X` or
    `--request`, else POST when it sends data, else GET. None when the command is not curl."""
    start = end = index
    while start > 0 and lines[start - 1][1].rstrip().endswith("\\"):
        start -= 1
    while end + 1 < len(lines) and lines[end][1].rstrip().endswith("\\"):
        end += 1
    command = " ".join(code for _, code, _ in lines[start : end + 1])
    at = command.rfind("curl ")
    if at < 0:
        return None
    command = command[at:]
    found = re.search(r"\s(?:-X\s*|--request[\s=])['\"]?([A-Za-z]+)", command)
    if found:
        return found.group(1).upper()
    if re.search(r"\s(?:-d|--data(?:-\w+)?|--json|-F|--form)(?=[\s=@'\"])", command):
        return "POST"
    return "GET"


def swift_method(lines: list[tuple[int, str, bool]], index: int) -> str | None:
    """The method of the `URLRequest` built on the site's line or the next two: its
    `.httpMethod = "X"` before the next request, `?` when it is not a literal, else GET (the
    default). None when no request is built there."""
    for j in range(index, min(index + 3, len(lines))):
        if "URLRequest(" in lines[j][1]:
            break
    else:
        return None
    for k in range(j, min(j + 8, len(lines))):
        code = lines[k][1]
        if k > j and ("URLRequest(" in code or re.search(r"\bfunc\s", code)):
            break
        found = re.search(r"\.httpMethod\s*=\s*(\S+)", code)
        if found:
            literal = re.match(r'"([A-Za-z]+)"', found.group(1))
            method = literal.group(1).upper() if literal else "?"
            return method if method in METHODS else "?"
    return "GET"


def statement(lines: list[tuple[int, str, bool]], index: int) -> str:
    text = ""
    for _, code, _ in lines[index : index + 6]:
        text += code
        if ";" in code or ".await" in code:
            break
    return text


def following(lines: list[tuple[int, str, bool]], index: int) -> str:
    """The next two code lines, for an argument written on its own line."""
    return "".join(code for _, code, _ in lines[index + 1 : index + 3])


def literal_after(text: str) -> str | None:
    """The path a call's first argument names: a literal, or a `format!` literal."""
    text = text.lstrip()
    text = re.sub(r"^(?:&?format!\(|&)\s*", "", text)
    found = STRING.match(text)
    return found.group(0)[1:-1] if found else None


def callee_before(code: str, at: int) -> tuple[str, str | None] | None:
    """The function whose argument starts at `at`, and the method literal written just before it:
    `("get", None)` for `get(bridge, `/x`)`, `("send", "POST")` for `send("POST", `/x`)` or
    `orbitHubSend(bridge, "PATCH", `/x`)`. None when the text there is not a call argument."""
    found = re.search(r"([\w.]+)\(\s*(?:[\w.]+\s*,\s*)?(?:\"(\w+)\"\s*,\s*)?$", code[:at])
    return (found.group(1), found.group(2)) if found else None


def enclosing(lines: list[tuple[int, str, bool]]) -> list[str | None]:
    """For each line, the function most recently declared at or above it."""
    names: list[str | None] = []
    current = None
    for _, code, _ in lines:
        for found in DECLARATION.finditer(code):
            current = found.group(1) or found.group(2)
        names.append(current)
    return names


def site_method(lines, index: int, rel: str, column: int, methods: list[dict]) -> str:
    """The HTTP method of a literal at `column` of a line: a callee `methods` maps, the Swift
    request or curl command it is in, else a method word nearby (`?` when none)."""
    code = lines[index][1]
    for entry in methods:
        if re.fullmatch(entry["file"], rel) and \
                re.search(re.escape(entry["call"]) + r"\(\s*(?:&?format!\(\s*)?$", code[:column]):
            return entry["method"]
    if rel.endswith(".swift"):
        found = swift_method(lines, index)
        if found:
            return found
    if rel.endswith(".sh") or "." not in rel.split("/")[-1]:
        found = curl_method(lines, index)
        if found:
            return found
    return method_near(lines, index)


def scan_text(text: str, rel: str, extractors: list[dict], methods: list[dict] | None = None,
              test_file: bool | None = None) -> list[dict]:
    """Every Hub call this file's code makes or allows, as scanner sites."""
    lines = code_lines(text, rel, test_file)
    names = enclosing(lines)
    extractors = [e for e in extractors if re.fullmatch(e["file"], rel)]
    methods = methods or []
    sites: list[dict] = []

    def add(index: int, kind: str, method: str, path: str, via: str | None = None) -> None:
        number, _, test = lines[index]
        site = {"file": rel, "line": number, "kind": kind, "method": method,
                "shape": shape(path), "test": test, "fn": names[index]}
        if "{dynamic}" in path:
            # The scanner could not read the path: a row must say which calls it makes.
            site["dynamic"] = True
        if via is not None:
            site["via"] = via
        sites.append(site)

    for index, (_, code, _) in enumerate(lines):
        for literal in STRING.finditer(code):
            body = literal.group(0)[1:-1]
            at = body.find("/api/v1")
            if at < 0:
                at = body.find("api/v1/")
                if at < 0:
                    continue
                body = "/" + body[at:]
                at = 0
            add(index, "literal", site_method(lines, index, rel, literal.start(), methods),
                body[at:] or "/api/v1")
        for call in HUB_REQUEST.finditer(code):
            path = literal_after(code[call.end():] + following(lines, index))
            prefix = "/api/v1" if ".at_root()" in statement(lines, index) else "/api/v1/conn"
            add(index, "hub-request", call.group(1).upper(),
                prefix + (path if path is not None else "/{dynamic}"))
        for _ in CAPABILITY.finditer(code):
            add(index, "capability", "*", "api.send")
        for call in CONTRACT_REQUEST.finditer(code):
            add(index, "contract-request", "*", f"contract:{call.group(1) or call.group(2)}")
        for extractor in extractors:
            for call in re.finditer(extractor["pattern"], code):
                add(index, "relative", *relative(extractor, call, code, lines, index, rel))
    if rel.endswith("conn-orbit/src/hub.rs"):
        sites += allowlist_arms(text, rel)
    return sites


def relative(extractor: dict, call: re.Match, code: str, lines, index: int, rel: str):
    """(method, path, helper) of one relative join an extractor found."""
    groups = call.groupdict()
    path = groups.get("path")
    rest = code[call.end():] + following(lines, index)
    if extractor.get("join") == "swift-url":
        # `base.appending(component: "me").appending(path: "x/\(id)")`: each join, in order.
        parts, at = [], 0
        while join := SWIFT_JOIN.match(rest, at):
            parts.append(join.group(1) if join.group(1) is not None else "{}")
            at = join.end()
        path = "/" + "/".join(parts) if parts else None
    elif path is None:
        path = literal_after(rest)
    helper = None
    if "helpers" in extractor:
        # A path handed to a function: the function decides the method. A method-aware sender
        # (`METHOD_ARGUMENT`) takes it from the literal method written before the path, so each
        # mutation site records its exact method; a variable method is `?`. An unknown function is `?`.
        helper, literal = callee_before(code, call.start()) or ("(no call)", None)
        method = extractor["helpers"].get(helper, "?")
        if method == METHOD_ARGUMENT:
            method = literal.upper() if literal and literal.upper() in METHODS else "?"
    else:
        method = (groups.get("method") or extractor.get("method") or
                  site_method(lines, index, rel, call.start(), [])).upper()
    return method, extractor["prefix"] + (path if path is not None else "/{dynamic}"), helper


def function_body(text: str, name: str, impl: str | None = None) -> tuple[str, int] | None:
    """(body, first line) of `fn name` (inside `impl <impl>` when given), to its closing brace."""
    start = 0
    if impl:
        found = re.search(r"\bimpl(?:<[^>]*>)?\s+" + re.escape(impl) + r"\b[^{]*\{", text)
        if not found:
            return None
        start = found.end()
    found = re.compile(r"\bfn\s+" + re.escape(name) + r"\b").search(text, start)
    if not found:
        return None
    open_at = text.find("{", found.end())
    depth = 0
    for at in range(open_at, len(text)):
        depth += {"{": 1, "}": -1}.get(text[at], 0)
        if depth == 0:
            return text[found.start() : at + 1], text[: found.start()].count("\n") + 1
    return None


def allowlist_arms(text: str, rel: str) -> list[dict]:
    """Each method and path shape conn-orbit's allowlist accepts, from its match arms."""
    sites = []
    for function, prefix in ARM_FUNCTIONS.items():
        found = function_body(text, function)
        if not found:
            sites.append({"file": rel, "line": 0, "kind": "allowlist", "method": "?",
                          "shape": f"missing allowlist function {function}", "test": False,
                          "fn": function})
            continue
        body, start = found
        for match in ARM.finditer(body):
            methods = [m.strip().upper() for m in match.group(1).split("|")]
            choices = []
            for part in match.group(2).split(","):
                part = part.strip()
                if part.startswith('"'):
                    choices.append([p.strip().strip('"') for p in part.split("|")])
                else:
                    choices.append(["{}"])
            paths = [prefix]
            for options in choices:
                paths = [p + "/" + o for p in paths for o in options]
            line = start + body[: match.start()].count("\n")
            for method in methods:
                for path in paths:
                    sites.append({"file": rel, "line": line, "kind": "allowlist", "method": method,
                                  "shape": path, "test": False, "fn": function})
    return sites


def allowlist_problems(text: str, rel: str, helpers: dict) -> list[str]:
    """The allowlist's arms are its only calls: anything else in its functions that could admit a
    request (an unknown helper, a method outside a parsed arm) fails instead of passing unseen."""
    problems = []
    for function in ARM_FUNCTIONS:
        found = function_body(text, function)
        if not found:
            continue
        body, start = found
        arms = [m.span() for m in ARM.finditer(body)]
        for call in re.finditer(r"(?<![.\w])([a-z_]\w*!?)\s*\(", body):
            name = call.group(1)
            if name not in RUST_KEYWORDS and name != function and not body[: call.start()].rstrip().endswith("fn") \
                    and name not in helpers:
                problems.append(f"allowlist {function} calls {name} at {rel}:"
                                f"{start + body[: call.start()].count(chr(10))}, which callers.json "
                                f"does not list: write its calls as match arms or list the helper")
        for word in re.finditer(r"\b" + ARM_METHOD + r"\b", body):
            if body[max(0, word.start() - 20) : word.start()].endswith("HubMethod::") or \
                    "use HubMethod" in body[max(0, word.start() - 30) : word.start()]:
                continue
            if not any(a <= word.start() < b for a, b in arms):
                problems.append(f"allowlist {function} admits {word.group(0)} outside a "
                                f"(method, Some([...])) arm at {rel}:"
                                f"{start + body[: word.start()].count(chr(10))}")
    return problems


def test_modules(root: Path, roots: list[str]) -> set[str]:
    """Files that a `#[cfg(test)] mod x;` declares: test code, though their names do not say so."""
    found: set[str] = set()
    for base in roots:
        top = root / base
        if not top.exists():
            continue
        for path in top.rglob("*.rs"):
            if any(part in SKIP_DIRS for part in path.relative_to(root).parts):
                continue
            try:
                text = path.read_text(encoding="utf-8")
            except (UnicodeDecodeError, OSError):
                continue
            if "cfg(" not in text:
                continue
            for match in TEST_MODULE.finditer(text):
                attribute = re.search(r'#\[path\s*=\s*"([^"]+)"\]', match.group(1))
                if attribute:
                    found.add((path.parent / attribute.group(1)).relative_to(root).as_posix())
                    continue
                here = path.parent if path.name in ("mod.rs", "lib.rs", "main.rs") \
                    else path.parent / path.stem
                name = match.group(2)
                for candidate in (here / f"{name}.rs", here / name / "mod.rs"):
                    found.add(candidate.relative_to(root).as_posix())
    return found


def in_scope(rel: str, entries: list[dict]) -> bool:
    return any(rel == e["path"] or rel.startswith(e["path"].rstrip("/") + "/") for e in entries)


def scan(root: Path, data: dict) -> list[dict]:
    ignored = {entry["file"] for entry in data["ignored_files"]}
    dev = data.get("dev_scope", [])
    tests = test_modules(root, data["roots"])
    sites = []
    for base in data["roots"]:
        top = root / base
        if not top.exists():
            continue
        for path in sorted(top.rglob("*")):
            if not path.is_file() or path.suffix not in SUFFIXES:
                continue
            if path.suffix == ".json" and path.name != "conn-panel.json":
                continue
            rel = path.relative_to(root).as_posix()
            if any(part in SKIP_DIRS for part in path.relative_to(root).parts) or rel in ignored \
                    or in_scope(rel, dev):
                continue
            try:
                text = path.read_text(encoding="utf-8")
            except (UnicodeDecodeError, OSError):
                continue
            if "api/v1" not in text and "HubRequest::" not in text and \
                    not CAPABILITY.search(text) and \
                    not any(re.fullmatch(e["file"], rel) for e in data["extractors"]):
                continue
            sites += scan_text(text, rel, data["extractors"], data.get("methods", []),
                               True if rel in tests else None)
    return sites


# ─── The document ───────────────────────────────────────────────────────────

def document_from(root: Path) -> dict:
    """A document of the shape `hub_inventory.py` passes, for a run of this script alone.

    Served operations from `docs/openapi.json`; release 2214's ids from `tests/release-2214.txt`
    with operations.txt's decision (`gap` for a `GAP:` reason) and inventory.json's retirement.
    """
    openapi = json.loads((root / OPENAPI).read_text(encoding="utf-8"))
    operations = [
        {"id": op.get("operationId"), "method": method.upper(), "path": path,
         "path_shape": shape(path), "support": "served"}
        for path, item in openapi["paths"].items()
        for method, op in item.items() if method.upper() in METHODS
    ]
    decisions = {}
    for line in (root / OPERATIONS).read_text(encoding="utf-8").splitlines():
        words = line.split("#", 1)[0].split()
        if words:
            reason = line.split("#", 1)[1].strip() if "#" in line else ""
            decisions[words[-1]] = (words[0] if len(words) == 2 else "generated", reason)
    inventory = root / INVENTORY
    retire = json.loads(inventory.read_text(encoding="utf-8")).get("retirement", {}) \
        if inventory.exists() else {}
    historical = []
    for line in (root / HISTORICAL).read_text(encoding="utf-8").splitlines():
        words = line.split("#", 1)[0].split()
        if len(words) == 3:
            kind, reason = decisions.get(words[0], (None, ""))
            historical.append({"id": words[0], "method": words[1], "path": words[2],
                               "support": kind, "gap": kind == "unsupported"
                               and reason.startswith("GAP:"), "retirement": retire.get(words[0])})
    return {"schema": "orbit-hub-inventory/1", "operations": operations,
            "historical": historical}


def lookup(document: dict, method: str, path: str) -> tuple[dict | None, dict | None]:
    """(served operation, release 2214 entry) of a call. Methods must be equal, and a literal
    segment only matches a literal segment, so `GET /api/v1/instances/resolve` is not
    `instance-show`. Parameter names never matter."""
    want = shape(path)
    served = next((op for op in document["operations"]
                   if op["method"] == method
                   and (op["path_shape"] if "path_shape" in op else shape(op["path"])) == want), None)
    old = next((h for h in document["historical"]
                if h["method"] == method and shape(h["path"]) == want), None)
    return served, old


# ─── Validation ─────────────────────────────────────────────────────────────

def load(root: Path) -> dict:
    return json.loads((root / DATA).read_text(encoding="utf-8"))


def row_problems(row: dict) -> list[str]:
    where = f"{row.get('consumer')} {row.get('file')}"
    problems = []
    if row.get("status") not in STATUSES:
        problems.append(f"bad status {row.get('status')!r} for {where}")
    if row.get("scope", "hub") not in SCOPES:
        problems.append(f"bad scope {row.get('scope')!r} for {where}")
    for key in ("consumer", "file", "site", "owner"):
        if not row.get(key):
            problems.append(f"row without {key}: {where}")
    calls = row.get("calls")
    if row.get("status") in CALL_STATUSES and calls == []:
        problems.append(f"a {row['status']} row must name its calls: {where}")
    if row.get("status") not in CALL_STATUSES and calls:
        problems.append(f"a {row['status']} row makes no call, but names {calls}: {where}")
    for call in calls or []:
        if call.get("method") not in METHODS or not str(call.get("path", "")).startswith("/api/v1"):
            problems.append(f"bad call {call} for {where}")
    if row.get("retirement") and row.get("status") not in GAP_STATUSES:
        problems.append(f"only a gap has a retirement: {where}")
    return problems


def word_problems(root: Path, row: dict) -> list[str]:
    """A row whose last `{}` is filled by a function's words (`site.words`): its calls must be
    exactly one per word that function returns, and every arm must return a literal."""
    spec = row["site"].get("words")
    if not spec:
        return []
    path = root / row["file"]
    found = function_body(path.read_text(encoding="utf-8"), spec["fn"], spec.get("impl")) \
        if path.exists() else None
    where = f"{spec.get('impl', '')}::{spec['fn']}".lstrip(":")
    if not found:
        return [f"{where} not found in {row['file']}: the row derives its calls from it"]
    body, start = found
    problems, words = [], []
    for arm in re.finditer(r"=>\s*([^,\n}]+)", body):
        value = arm.group(1).strip()
        if re.fullmatch(r'"[^"]*"', value):
            words.append(value[1:-1])
        else:
            problems.append(f"{where} has an arm that is not a literal word at {row['file']}:"
                            f"{start + body[: arm.start()].count(chr(10))}: {value}")
    head, _, tail = row["site"]["shape"].rpartition("{}")
    derived = {(row["site"]["method"], head + w + tail) for w in words}
    named = {(c["method"], shape(c["path"])) for c in row.get("calls") or []}
    for method, path in sorted(derived - named):
        problems.append(f"{where} in {row['file']} sends {method} {path}, which its row "
                        f"({row['consumer']}) does not name: add the call")
    for method, path in sorted(named - derived):
        problems.append(f"{row['consumer']} names {method} {path}, which {where} in "
                        f"{row['file']} no longer sends")
    return problems


def boundary_problems(root: Path, data: dict) -> list[str]:
    """Each guard on a dynamic path still has its shape: its pattern occurs `count` times in the
    file's code (comments and test code left out)."""
    problems = []
    for entry in data.get("boundaries", []):
        path = root / entry["file"]
        text = path.read_text(encoding="utf-8") if path.exists() else ""
        code = "\n".join(c for _, c, test in code_lines(text, entry["file"]) if not test)
        found = len(re.findall(entry["pattern"], code))
        if found != entry["count"]:
            problems.append(f"boundary changed: {entry['what']} ({entry['file']}) matches "
                            f"{found} times, not {entry['count']}; review the calls it lets "
                            f"through and update callers.json")
    hub_client = next((r["file"] for r in data["rows"] if r["site"]["kind"] == "allowlist"), None)
    if hub_client and (root / hub_client).exists():
        problems += allowlist_problems((root / hub_client).read_text(encoding="utf-8"), hub_client,
                                       data.get("allowlist_helpers", {}))
    return problems


def inventory(root: Path, document: dict) -> tuple[list[dict], list[dict], list[str]]:
    """(one record per call, one record per classified non-call, problems no row owns)."""
    root = Path(root)
    data = load(root)
    sites = scan(root, data)
    claimed: set[int] = set()
    calls_out: list[dict] = []
    other: list[dict] = []
    seen: dict[tuple, str] = {}
    baseline, loose = baseline_entries(data)
    gaps: dict[tuple, list[str]] = {}

    for row in data["rows"]:
        problems = row_problems(row) + word_problems(root, row)
        site = row["site"]
        key = (row["file"], site["kind"], site["method"], site["shape"], site.get("fn"))
        if key in seen:
            problems.append(f"two rows name the site {site['method']} {site['shape']} in "
                            f"{row['file']} ({seen[key]}, {row['consumer']}): merge them")
        seen[key] = row["consumer"]
        matches = [i for i, s in enumerate(sites)
                   if s["file"] == row["file"] and s["method"] == site["method"]
                   and s["shape"] == site["shape"] and s["kind"] == site["kind"] and not s["test"]
                   and ("fn" not in site or s["fn"] == site["fn"])]
        expected = site.get("count", 1)
        if not matches:
            problems.append(f"stale caller row: {site['method']} {site['shape']} "
                            f"({row['consumer']}) not found in {row['file']}"
                            + (f" fn {site['fn']}" if "fn" in site else ""))
        elif len(matches) != expected:
            problems.append(f"{row['file']} has {len(matches)} {site['kind']} sites "
                            f"{site['method']} {site['shape']} (lines "
                            f"{', '.join(str(sites[i]['line']) for i in matches)}), its row "
                            f"names {expected}: document the new one")
        claimed.update(matches)
        lines = sorted({sites[i]["line"] for i in matches})
        base = {
            "client": row["consumer"], "consumer": row["consumer"],
            "source": f"{row['file']}:{lines[0]}" if lines else row["file"],
            "kind": site["kind"], "status": row["status"], "scope": row.get("scope", "hub"),
            "contract_owner": row["owner"], "fixture": row.get("fixture"), "note": row.get("note"),
            "sites": len(matches),
        }
        if row["status"] in CALL_STATUSES and not row.get("calls") and \
                (site["method"] not in METHODS or any(sites[i].get("dynamic") for i in matches)):
            problems.append(f"unclassified dynamic route: {site['method']} {site['shape']} "
                            f"({row['consumer']}) at {base['source']} is a gap until its row "
                            f"names the calls it makes")
        if row["status"] not in CALL_STATUSES:
            other.append({**base, "id": None, "method": None, "path": None,
                          "retirement": row.get("retirement"), "problems": problems})
            continue
        for number, call in enumerate(row.get("calls") or
                                      [{"method": site["method"], "path": site["shape"]}]):
            served, old = lookup(document, call["method"], call["path"])
            # The row's own problems once, on its first call; each call adds its own.
            mine = list(problems) if number == 0 else []
            status = row["status"]
            name = f"{call['method']} {call['path']}"
            if status == "supported" and not served:
                mine.append(f"not served: {name} ({row['consumer']}) is marked supported")
            if status in GAP_STATUSES and served:
                mine.append(f"now served: {name} is {served['id']}; mark it supported")
            retirement = row.get("retirement")
            if status in GAP_STATUSES and not served:
                if old and "unsupported" in (old.get("support"), old.get("kind")):
                    # A release 2214 id: inventory.json owns its retirement, operations.txt its GAP.
                    if retirement:
                        mine.append(f"{name} is {old['id']}: its retirement belongs in "
                                    f"inventory.json, not callers.json")
                    retirement = old.get("retirement")
                elif not retirement or not retirement.get("owner") or \
                        len(retirement.get("reason", "")) < 20:
                    mine.append(f"gap without a retirement owner and a concrete reason: {name} "
                                f"({row['consumer']})")
            if status in GAP_STATUSES:
                key = (row["consumer"], row["file"], call["method"], shape(call["path"]), status)
                gaps.setdefault(key, []).extend(str(n) for n in lines)
                entry = baseline.get(key)
                if entry is None:
                    mine.append(f"unsupported Hub call outside the reviewed baseline: "
                                f"{row['consumer']} {name} ({status}) at {base['source']}; the "
                                f"served API has no such route, so add the route or remove the call")
                elif entry.get("sites") != len(matches) and len(matches) == expected:
                    # A raised row `count` cannot grow a gap: the baseline names its sites too.
                    mine.append(f"unsupported Hub call {row['consumer']} {name} ({status}) has "
                                f"{len(matches)} call sites in {row['file']} (lines "
                                f"{', '.join(map(str, lines)) or 'none'}), its baseline entry "
                                f"names {entry.get('sites')}")
            known = served or old or {}
            calls_out.append({**base, "id": known.get("id"), "method": call["method"],
                              "path": known.get("path", call["path"]),
                              "retirement": retirement, "problems": mine})

    for key, entry in baseline.items():
        if key not in gaps:
            consumer, file, method, path, status = key
            loose.append(f"stale unsupported exception: {consumer} {method} {entry['path']} "
                         f"({status}) is no longer called from {file}; remove it from the "
                         f"baseline in callers.json")
    for i, s in enumerate(sites):
        if i not in claimed and not s["test"]:
            via = f" via {s['via']}" if s.get("via") and s["method"] == "?" else ""
            loose.append(f"undocumented Hub call: {s['method']} {s['shape']}{via} "
                         f"at {s['file']}:{s['line']}")
    loose += boundary_problems(root, data)
    for check in data["non_callers"]:
        record = non_caller(root, check)
        other.append(record)
    loose += conn_mac_view(root, data, calls_out, document)["problems"]
    return calls_out, other, loose


def baseline_entries(data: dict) -> tuple[dict[tuple, dict], list[str]]:
    """The reviewed, exact list of unsupported Hub calls (`unsupported` in callers.json), keyed by
    caller, file, method, path shape and status, and the problems of the list itself."""
    out: dict[tuple, dict] = {}
    problems: list[str] = []
    for entry in data.get("unsupported", []):
        where = f"{entry.get('caller')} {entry.get('method')} {entry.get('path')}"
        if entry.get("status") not in GAP_STATUSES or entry.get("method") not in METHODS or \
                not str(entry.get("path", "")).startswith("/api/v1/") or not entry.get("file") or \
                not isinstance(entry.get("sites"), int) or entry["sites"] < 1:
            problems.append(f"bad unsupported baseline entry: {where} ({entry})")
            continue
        key = (entry.get("caller"), entry["file"], entry["method"], shape(entry["path"]),
               entry["status"])
        if key in out:
            problems.append(f"two unsupported baseline entries for {where} in {entry['file']}")
        out[key] = entry
    return out, problems


# ─── Conn decisions ────────────────────────────────────────────────────

# The only calls the `conn_client` block may exclude, each (caller, method, path shape) mapped to
# the slice that owns its decision. None is excludable since 2D-4 removed the iPhone's push
# registration, the last excluded pair.
EXCLUDABLE: dict[tuple[str, str, str], str] = {}


def text_missing(entry: dict, *keys: str) -> list[str]:
    """The keys with no text, each written with its article (`an owner`, `a reason`)."""
    return [("an " if k[0] in "aeiou" else "a ") + k
            for k in keys if not isinstance(entry.get(k), str) or not entry[k].strip()]


def conn_mac_view(root: Path, data: dict, calls: list[dict], document: dict) -> dict:
    """Every request Conn makes or made that Hub does not serve, with its decision.

    A request is a release 2214 id that operations.txt marks `unsupported`, or a live gap call of a
    Conn client (`conn_client.clients`). Each ends as `replaced`, `removal`, `excluded`, `conn_server`
    (Conn Server's: a GAP id owned by inventory.json, or a `conn_server` entry) or UNRESOLVED.
    Returns {"requests": [...], "problems": [...], "counts": {...}}.
    """
    block = data.get("conn_client")
    problems: list[str] = []
    if not isinstance(block, dict):
        problems.append("callers.json has no `conn_client` block: every Conn request Hub does "
                        "not serve needs a decision")
        block = {}
    clients, conn_server_clients = block.get("clients", []), block.get("conn_server_clients", [])
    consumers = {r["consumer"] for r in data["rows"]}
    for name in clients + conn_server_clients:
        if name not in consumers:
            problems.append(f"conn_client names the client {name}, which no callers.json row has")
    for name in sorted(set(clients) & set(conn_server_clients)):
        problems.append(f"conn_client lists {name} as both Conn and Conn Server")
    # A `local` call goes to a nested fleet's own Hub, which may be an older build, never to the Hub.
    live = [r for r in calls if r["status"] in GAP_STATUSES and r["scope"] != "local"]
    for r in live:
        if r["client"] not in clients and r["client"] not in conn_server_clients:
            problems.append(f"unclassified client for an unsupported call: {r['client']} "
                            f"{r['method']} {r['path']} at {r['source']}; list it in conn_client.clients "
                            f"or conn_client.conn_server_clients")
    live = [r for r in live if r["client"] in clients]

    unsupported = {h["id"]: h for h in document["historical"]
                   if "unsupported" in (h.get("support"), h.get("kind"))}
    owned = {i for i, h in unsupported.items() if h.get("gap")}
    for i in sorted(owned):
        if "retirement" in unsupported[i] and not unsupported[i]["retirement"]:
            problems.append(f"release 2214 GAP id {i} has no retirement owner in inventory.json")

    data_cache: dict[str, str | None] = {}

    def source_text(rel: str) -> str | None:
        if rel not in data_cache:
            path = root / rel
            data_cache[rel] = path.read_text(encoding="utf-8") if path.is_file() else None
        return data_cache[rel]

    def served_problem(label: str, method: str, path: str) -> str | None:
        served, _ = lookup(document, method, path)
        return f"conn_client decision {label}: {method} {path} is served ({served['id']}); it is not " \
               f"a gap" if served else None

    def check_served(label: str, op: dict, what: str) -> None:
        missing = text_missing(op, "operationId", "method", "path")
        if missing or op["method"] not in METHODS:
            problems.append(f"conn_client decision {label}: {what} needs operationId, method and "
                            f"path: {op}")
            return
        served, _ = lookup(document, op["method"], op["path"])
        if not served:
            problems.append(f"conn_client decision {label}: {what} {op['operationId']} "
                            f"{op['method']} {op['path']} is not served by docs/openapi.json")
        elif served["id"] != op["operationId"]:
            problems.append(f"conn_client decision {label}: {what} {op['method']} {op['path']} is "
                            f"served as {served['id']}, not {op['operationId']}")

    def check_call_site(label: str, site: dict, withs: list[dict]) -> None:
        """Each replacement is a shipped supported call inside `fn`, or inside a helper of the same
        file that `fn` calls and that the site names in `via`."""
        if not isinstance(site, dict) or text_missing(site, "file", "fn"):
            problems.append(f"conn_client decision {label}: call_site needs file and fn")
            return
        via = site.get("via", [])
        if not isinstance(via, list) or not all(isinstance(v, str) and v for v in via):
            problems.append(f"conn_client decision {label}: call_site via must list function names")
            return
        text = source_text(site["file"])
        if text is None:
            problems.append(f"conn_client decision {label}: call_site file {site['file']} not found")
            return
        # Only shipped code counts: test items and comments are blanked, line numbers kept.
        shipped = [""] * (text.count("\n") + 1)
        for number, code, in_test in code_lines(text, site["file"]):
            if not in_test:
                shipped[number - 1] = code
        text = strip_block_comments("\n".join(shipped))
        spans: list[tuple[int, int]] = []
        used: list[str] = []
        for name in [site["fn"]] + via:
            found = function_body(text, name) if site["file"].endswith(".rs") else None
            if not found:
                problems.append(f"conn_client decision {label}: fn {name} not found in shipped "
                                f"code of {site['file']}")
                continue
            body, first = found
            if name != site["fn"]:
                own = function_body(text, site["fn"])
                if own and not re.search(r"\b" + re.escape(name) + r"\s*\(", own[0]):
                    problems.append(f"conn_client decision {label}: fn {site['fn']} does not call "
                                    f"its via helper {name}")
                    continue
            spans.append((first, first + body.count("\n")))
            used.append(name)
        if not spans:
            return
        for op in withs:
            if not any(r["status"] == "supported" and r["kind"] != "allowlist"
                       and r["source"].rsplit(":", 1)[0] == site["file"]
                       and any(a <= int(r["source"].rsplit(":", 1)[1]) <= b for a, b in spans)
                       and r["method"] == op.get("method")
                       and shape(r["path"]) == shape(str(op.get("path")))
                       for r in calls):
                names = " or ".join(used)
                problems.append(f"conn_client decision {label}: fn {names} in {site['file']} makes "
                                f"no shipped supported call {op.get('method')} {op.get('path')}")

    def live_key(r: dict) -> tuple:
        """A live gap call: client, method, path shape, file and status. A decision covers only
        calls that match all five, so a new file or a new status is a new, unclassified call."""
        return (r["client"], r["method"], shape(r["path"]), r["source"].rsplit(":", 1)[0],
                r["status"])

    site_limits: dict[tuple, int] = {}  # live key -> call sites its decision or exclusion names
    entries: dict[str, dict] = {}      # label -> request row
    seen_ids: set[str] = set()
    call_keys: dict[tuple, str] = {}   # (client, method, shape) -> label, for live-call entries
    for d in block.get("decisions", []):
        request, call = d.get("request"), d.get("call")
        if (request is None) == (call is None):
            problems.append(f"conn_client decision needs exactly one of request and call: {d}")
            continue
        method, path = d.get("method"), d.get("path")
        label = request or f"{call} {method} {path}"
        if method not in METHODS or not str(path).startswith("/api/v1/"):
            problems.append(f"conn_client decision {label}: bad method or path: {method} {path}")
            continue
        status = d.get("decision")
        if request:
            if request in seen_ids or request in entries:
                problems.append(f"conn_client decision {request}: decided more than once")
            seen_ids.add(request)
            if request in owned:
                problems.append(f"conn_client decision {request}: a GAP id is owned by its "
                                f"inventory.json retirement, not by a decision")
            old = unsupported.get(request)
            if old is None:
                problems.append(f"conn_client decision {request}: not an unsupported release 2214 id")
            elif (old["method"], shape(old["path"])) != (method, shape(path)):
                problems.append(f"conn_client decision {request}: {method} {path} differs from "
                                f"release 2214's {old['method']} {old['path']}")
        else:
            for field in text_missing(d, "file", "status"):
                problems.append(f"conn_client decision {label}: a live call decision needs {field}")
            key = (call, method, shape(path), d.get("file"), d.get("status"))
            if key in call_keys:
                problems.append(f"conn_client decision {label}: decided more than once")
            call_keys[key] = label
            site_limits[key] = d.get("sites", 1)
            if not any(live_key(r) == key for r in live):
                problems.append(f"stale conn_client decision: {label} is not an unsupported call "
                                f"any Conn client makes")
        entries[label] = {"request": request, "call": call, "method": method, "path": path,
                          "status": status, "detail": {}}
        served = served_problem(label, method, path)
        if served:
            problems.append(served)
        if status == "replaced":
            withs = d.get("with")
            if not isinstance(withs, list) or not withs:
                problems.append(f"conn_client decision {label}: a replacement needs `with`")
                withs = []
            for op in withs:
                check_served(label, op, "replacement")
            check_call_site(label, d.get("call_site"), withs)
            if len(str(d.get("equivalence", "")).strip()) < 20:
                problems.append(f"conn_client decision {label}: a replacement needs a concrete "
                                f"`equivalence`")
            lost = d.get("lost")
            if lost is not None:
                # What the served operations do not carry is a removal of its own: owned, with
                # its impact, and not adopted until Nick decides.
                if not isinstance(lost, dict):
                    problems.append(f"conn_client decision {label}: `lost` must be an object")
                    lost = {}
                for key in text_missing(lost, "what", "owner", "impact"):
                    problems.append(f"conn_client decision {label}: `lost` needs {key}")
                if lost.get("adopted") is not False:
                    problems.append(f"conn_client decision {label}: `lost` adopted must be false "
                                    f"until Nick decides")
                if lost.get("decide") != "Nick":
                    problems.append(f"conn_client decision {label}: `lost` decide must be Nick")
            entries[label]["detail"] = {
                "with": [f"{o.get('operationId')} {o.get('method')} {o.get('path')}" for o in withs],
                "call_site": d.get("call_site"), "equivalence": d.get("equivalence"),
                "lost": lost}
        elif status == "removal":
            for key in text_missing(d, "owner", "impact"):
                problems.append(f"conn_client removal {label}: needs {key}")
            if d.get("adopted") is not False:
                problems.append(f"conn_client removal {label}: adopted must be false until Nick "
                                f"decides")
            if d.get("decide") != "Nick":
                problems.append(f"conn_client removal {label}: decide must be Nick")
            for op in d.get("partial", []):
                check_served(label, op, "partial")
            entries[label]["detail"] = {k: d.get(k) for k in ("owner", "impact", "adopted",
                                                                "decide", "partial")}
        else:
            problems.append(f"conn_client decision {label}: decision must be replaced or removal, "
                            f"not {status!r}")

    rows: list[dict] = []
    conn_servers: dict[str, dict] = {}
    for s in block.get("conn_server", []):
        request = s.get("request")
        for key in text_missing(s, "request", "owner", "reason"):
            problems.append(f"conn_client conn_server entry {request}: needs {key}")
        if request in conn_servers or request in seen_ids:
            problems.append(f"conn_client conn_server entry {request}: listed or decided more than once")
        if request in owned:
            problems.append(f"conn_client conn_server entry {request}: a GAP id is owned by its "
                            f"inventory.json retirement, not here")
        elif request not in unsupported:
            problems.append(f"conn_client conn_server entry {request}: not an unsupported release 2214 id")
        conn_servers[request] = s

    for h in document["historical"]:
        i = h["id"]
        if i not in unsupported:
            continue
        row = {"request": i, "call": None, "method": h["method"], "path": h["path"],
               "status": "UNRESOLVED", "detail": {}}
        if i in owned:
            retirement = h.get("retirement") or {}
            row.update(status="conn_server", detail={"owner": retirement.get("owner"),
                                                 "reason": "GAP: owned by inventory.json"})
        elif i in entries and entries[i]["request"] == i:
            row = entries[i]
        elif i in conn_servers:
            row.update(status="conn_server", detail={"owner": conn_servers[i].get("owner"),
                                                 "reason": conn_servers[i].get("reason")})
        else:
            problems.append(f"release 2214 id {i} ({h['method']} {h['path']}) is unsupported and "
                            f"has no Conn decision, conn_server entry or GAP retirement")
        rows.append(row)

    excluded: dict[tuple, dict] = {}
    for e in block.get("excluded", []):
        key = (e.get("caller"), e.get("method"), shape(str(e.get("path"))), e.get("file"),
               e.get("status"))
        label = f"{e.get('caller')} {e.get('method')} {e.get('path')}"
        for field in text_missing(e, "caller", "method", "path", "file", "status", "owner",
                                  "reason"):
            problems.append(f"Conn exclusion {label}: needs {field}")
        site_limits[key] = e.get("sites", 1)
        owner = EXCLUDABLE.get(key[:3])
        if owner is None or e.get("owner") != owner:
            problems.append(f"Conn exclusion not allowed: {label}; only a call listed in "
                            f"EXCLUDABLE may be excluded, under its owning slice")
        if key in excluded:
            problems.append(f"Conn exclusion {label}: listed more than once")
        excluded[key] = e
        if not any(live_key(r) == key for r in live):
            problems.append(f"stale Conn exclusion: {label} is not called any more; remove "
                            f"the entry")

    groups: dict[tuple, list[dict]] = {}
    for r in live:
        groups.setdefault(live_key(r), []).append(r)
    for key, group in groups.items():
        r = group[0]
        label = call_keys.get(key)
        # Count source sites, not records: one row can cover several sites (`count`).
        found = sum(x.get("sites", 1) for x in group)
        if (label or key in excluded) and found > site_limits.get(key, 1):
            problems.append(f"Conn call {r['method']} {r['path']} ({r['client']}) has "
                            f"{found} sites in {key[3]}; its entry names "
                            f"{site_limits.get(key, 1)}: "
                            + ", ".join(x["source"] for x in group))
        row = {"request": None, "call": r["client"], "method": r["method"], "path": r["path"],
               "source": r["source"], "status": "UNRESOLVED", "detail": {}}
        if label and key in excluded:
            problems.append(f"Conn call {r['method']} {r['path']} ({r['client']}) is both "
                            f"decided and excluded")
        elif label:
            row = {**entries[label], "source": r["source"]}
        elif key in excluded:
            row.update(status="excluded", detail={"owner": excluded[key].get("owner"),
                                                  "reason": excluded[key].get("reason")})
        else:
            for x in group:
                problems.append(f"unclassified Conn call: {x['method']} {x['path']} "
                                f"({x['client']}) at {x['source']}")
        rows.append(row)

    count = {s: sum(r["status"] == s for r in rows)
             for s in ("UNRESOLVED", "replaced", "removal", "excluded", "conn_server")}
    counts = {"unresolved": count["UNRESOLVED"], "replaced": count["replaced"],
              "removal": count["removal"], "excluded": count["excluded"],
              "conn_server": count["conn_server"],
              "conn_server_gap": sum(r["status"] == "conn_server" and r["request"] in owned for r in rows),
              "replaced_with_loss": sum(r["status"] == "replaced" and bool(r["detail"].get("lost"))
                                        for r in rows)}
    return {"requests": rows, "problems": problems, "counts": counts}


def validate(root: Path, document: dict) -> list[dict]:
    """The join `hub_inventory.py` calls: one record per call, then one record (id None) per
    problem that belongs to no call, such as an undocumented call site."""
    records, _ = validate_with_non_calls(root, document)
    return records


def validate_with_non_calls(root: Path, document: dict) -> tuple[list[dict], list[dict]]:
    """Return validation records and classified non-calls from the same scan."""
    calls, other, loose = inventory(root, document)
    records = list(calls)
    for record in other:
        for problem in record["problems"]:
            records.append({**record, "problems": [problem]})
    for problem in loose:
        found = re.search(r" at (\S+:\d+)", problem)
        source = found.group(1).rstrip(",:") if found else None
        records.append({"id": None, "method": None, "path": None, "client": None,
                        "consumer": None, "source": source, "status": None,
                        "problems": [problem]})
    return records, other


def non_caller(root: Path, check: dict) -> dict:
    """A classified non-call stays one: its source still holds, and its symbol runs only in tests."""
    path = root / check["file"]
    text = path.read_text(encoding="utf-8") if path.exists() else ""
    problems = []
    if not re.search(check["holds"], text, re.S):
        problems.append(f"classification broken: {check['what']} ({check['file']}) no longer "
                        f"holds; add a caller row")
    symbol = check.get("only_in_tests")
    if symbol:
        for other in sorted((root / "conn").rglob("*.rs")):
            if any(part in SKIP_DIRS for part in other.parts):
                continue
            rel = other.relative_to(root).as_posix()
            content = other.read_text(encoding="utf-8", errors="replace")
            if symbol not in content:
                continue
            for number, code, test in code_lines(content, rel):
                if re.search(r"\b" + re.escape(symbol) + r"\(", code) and not test \
                        and not re.search(r"\bfn " + re.escape(symbol) + r"\(", code):
                    problems.append(f"classification broken: {check['what']} is called outside "
                                    f"tests at {rel}:{number}; add a caller row")
    return {"id": None, "method": None, "path": None, "client": check["what"],
            "consumer": check["what"], "source": check["file"], "kind": "classified",
            "status": check["status"], "retirement": check.get("retirement"),
            "note": check.get("note"), "problems": problems}


# ─── CLI ────────────────────────────────────────────────────────────────────

def is_conn(record: dict) -> bool:
    return record["source"].startswith("conn/")


def counts(calls: list[dict], other: list[dict]) -> dict:
    by_status: dict[str, int] = {}
    for r in calls:
        by_status[r["status"]] = by_status.get(r["status"], 0) + 1
    shipped = [r for r in calls if r["kind"] != "allowlist"]
    runs = [r for r in shipped if r["status"] != "test-only"]
    served = [r for r in runs if r["status"] == "supported"]
    return {
        "call_records": len(calls),
        "by_status": dict(sorted(by_status.items())),
        # The allowlist arms are permissions, not calls: each names a call the uses below make.
        "allowlist_arms": sum(r["kind"] == "allowlist" for r in calls),
        "use_records": len(shipped),
        "use_records_in_shipped_code": len(runs),
        "use_records_test_only": len(shipped) - len(runs),
        "served_ids_called": len({r["id"] for r in served}),
        "served_ids_called_by": {
            "conn": len({r["id"] for r in served if is_conn(r)}),
            "orbit": len({r["id"] for r in served if not is_conn(r)}),
            "orbit_local": len({r["id"] for r in served if not is_conn(r) and r["scope"] == "local"}),
        },
        "historical_gap_ids_called": sorted({r["id"] for r in shipped
                                             if r["status"] in GAP_STATUSES and r["id"]}),
        "calls_without_id": sorted({f"{r['method']} {r['path']}" for r in shipped if not r["id"]}),
        # Each client's call records, and every unsupported one with its call site.
        "use_records_by_client": dict(sorted(
            (c, sum(r["client"] == c for r in shipped)) for c in {r["client"] for r in shipped})),
        "unsupported_calls": sorted(f"{r['client']} {r['method']} {r['path']} ({r['status']}) at "
                                    f"{r['source']}" for r in shipped if r["status"] in GAP_STATUSES),
        "classified_non_calls": len(other),
    }


def dev_scope(root: Path, data: dict) -> list[dict]:
    """The dev and test tools the scan leaves out, with how many of their files name `/api/v1`."""
    out = []
    for entry in data.get("dev_scope", []):
        top = root / entry["path"]
        files = [top] if top.is_file() else sorted(p for p in top.rglob("*") if p.is_file()) \
            if top.exists() else []
        named = 0
        for path in files:
            if any(part in SKIP_DIRS for part in path.relative_to(root).parts):
                continue
            try:
                named += "api/v1" in path.read_text(encoding="utf-8")
            except (UnicodeDecodeError, OSError):
                continue
        out.append({**entry, "files_naming_api_v1": named})
    return out


def inputs(root: Path) -> list[str]:
    """The files a check reads besides the scan: enough for a sparse copy that still passes."""
    data = load(root)
    named = {row["file"] for row in data["rows"]} | {c["file"] for c in data["non_callers"]} | \
        {b["file"] for b in data.get("boundaries", [])}
    named |= {d["call_site"]["file"] for d in data.get("conn_client", {}).get("decisions", [])
              if isinstance(d.get("call_site"), dict) and d["call_site"].get("file")}
    return sorted(named | {DATA.as_posix(), OPENAPI.as_posix(), OPERATIONS.as_posix(),
                           HISTORICAL.as_posix(), INVENTORY.as_posix()})


def print_conn_mac(view: dict, json_out: str | None) -> int:
    """Each Conn request with its decision (or UNRESOLVED), the counts, then every problem.
    Exit 1 when any request is unresolved or a decision is invalid."""
    if json_out is not None:
        out = json.dumps({"counts": view["counts"], "requests": view["requests"],
                          "problems": view["problems"]}, indent=2) + "\n"
        if json_out == "-":
            sys.stdout.write(out)
        else:
            Path(json_out).write_text(out, encoding="utf-8")
    else:
        for r in view["requests"]:
            name = r["request"] or f"{r['call']} (live call at {r.get('source')})"
            detail = r["detail"]
            if r["status"] == "replaced":
                site = detail.get("call_site") if isinstance(detail.get("call_site"), dict) else {}
                text = "with " + "; ".join(detail.get("with") or []) + \
                       f" ({site.get('file', 'no call_site')} fn {site.get('fn', '?')})"
                if isinstance(detail.get("lost"), dict) and detail["lost"]:
                    text += f"; loses {detail['lost'].get('what')} (not adopted; Nick decides)"
            elif r["status"] == "removal":
                text = f"owner {detail.get('owner')}; not adopted; Nick decides"
            elif r["status"] in ("excluded", "conn_server"):
                text = f"owner {detail.get('owner')}"
            else:
                text = "no decision"
            print(f"{r['status']:<10} {name}: {r['method']} {r['path']}  {text}".rstrip())
        c = view["counts"]
        print(f"conn_client: unresolved {c['unresolved']}, replaced {c['replaced']} "
              f"({c['replaced_with_loss']} with loss), removal "
              f"{c['removal']}, excluded {c['excluded']}, conn_server {c['conn_server']} "
              f"({c['conn_server_gap']} GAP)"
              + (f"; coverage incomplete: {c['inventory_problems']} inventory problems"
                 if c.get("inventory_problems") else ""))
    # JSON on stdout carries the problems itself; the FAIL lines then go to stderr.
    stream = sys.stderr if json_out == "-" else sys.stdout
    for problem in view["problems"]:
        print(f"FAIL {problem}", file=stream)
    return 1 if view["counts"]["unresolved"] or view["problems"] else 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("command", choices=("check", "report", "files", "conn_client"))
    parser.add_argument("--root", type=Path, default=HERE.parent.parent)
    parser.add_argument("--json", help="report, conn_client: write the records here (- for stdout)")
    args = parser.parse_args(argv)
    try:
        if args.command == "files":
            print("\n".join(inputs(args.root)))
            return 0
        document = document_from(args.root)
        calls, other, loose = inventory(args.root, document)
        view = conn_mac_view(args.root, load(args.root), calls, document)
    except (OSError, ValueError, KeyError) as error:
        print(f"callers: cannot read inputs: {error}", file=sys.stderr)
        return 2
    problems = [p for r in calls + other for p in r["problems"]] + loose
    if args.command == "conn_client":
        # A call the scanner cannot classify is not a Conn gap yet, but coverage is not
        # complete either: the report carries every inventory problem and fails on it.
        others = [p for p in problems if p not in view["problems"]]
        view = {**view, "problems": others + view["problems"],
                "counts": {**view["counts"], "inventory_problems": len(others)}}
        return print_conn_mac(view, args.json)
    summary = counts(calls, other)
    summary["conn_client"] = view["counts"]
    if args.command == "report":
        out = json.dumps({"counts": summary, "calls": calls, "classified": other,
                          "dev_scope": dev_scope(args.root, load(args.root))}, indent=2) + "\n"
        if args.json in (None, "-"):
            sys.stdout.write(out)
        else:
            Path(args.json).write_text(out, encoding="utf-8")
    else:
        print("callers: " + json.dumps(summary, sort_keys=True))
    for problem in problems:
        print(f"FAIL {problem}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
