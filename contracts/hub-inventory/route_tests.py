"""Which Hub operations a Rust test calls over HTTP, read from the test code alone.

`hub_inventory.py check` joins this to the document. Nothing is compiled, and no test is named by hand: a call counts
when a `#[test]` function makes a request that carries both the operation's method and its path. The scan reads

- test code only: `*_tests.rs`, `tests.rs`, files under a `tests/` folder, `#[cfg(test)]` modules (inline or in their
  own file, with the modules they declare) and `crates/hub/tests`. Comments and `route_inventory_tests.rs`, which
  calls every registered route in one loop, count for nothing;
- these requests: `call`/`call_raw(state, method, path, ..)`, `.request(method, path)`, `.get(path)` and its siblings on
  an `Application`, and `Request::builder().method(..).uri(..)`;
- the same requests one helper away: a function, method or closure in test code that makes one of them. What depends on
  the helper's parameters counts only at a call of the helper, with that call's arguments.

A name means what Rust makes it mean: the enclosing blocks and module first, then the `use` that imports it, through
re-exports. A method belongs to its receiver's declared type, and two types are one only when one item defines both.
Neither is ever matched by its spelling alone. The fixtures the Hub's crates share (`orbit_hub_core::testing` and
`crates/hub-test-support`) give names, types and helpers; a request in them counts only when a test calls the helper.

A method or path resolves through literals, `format!`, `const` and `let` bindings, helpers that return a path, and
`for` loops over an array, element by element, so a method stays with its own path. What stays unknown is a HOLE: it
fills a `{parameter}` segment and never a fixed one.
"""

from __future__ import annotations

import bisect
import collections
import functools
import os
import re
from pathlib import Path

HOLE = "\0"
# A helper's parameter outside any call of the helper, or text derived from one: such a request names no route.
UNBOUND = "\1"
ROUTE_PROBES = ("route_inventory_tests.rs",)
VERBS = ("GET", "POST", "PUT", "PATCH", "DELETE")
# Bounds on the values of one expression and on the loop elements tried for one call.
MAX_VALUES, MAX_FRAMES, MAX_DEPTH = 64, 256, 8
# Test fixtures the Hub's crates share. A request in them counts only when a test calls the helper that makes it.
SUPPORT_CRATE, SUPPORT_FEATURE = "hub-test-support", 'feature = "test-fixtures"'
# A helper can send its request through one more helper.
MAX_HELPERS = 2

LITERAL = re.compile(r'//[^\n]*|/\*|\bb?r(#*)".*?"\1|"[^"\\]*(?:\\.[^"\\]*)*"|\'(?:\\[^\n\']+|\\\'|[^\\\'\n])\'', re.S)
BLOCK_COMMENT = re.compile(r"/\*|\*/")
BRACKET = re.compile(r"[()\[\]{}]")
MODULE = re.compile(r"mod\s+(\w+)\s*([;{])")
ATTRIBUTES = re.compile(r"((?:#\[[^\]]*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?$")
MODULE_PATH = re.compile(r'path\s*=\s*"([^"]+)"')
CONSTANT = re.compile(r"const\s+(\w+)\s*:\s*&(?:'static\s+)?str\s*=\s*(\"[^\"]*\")")
BINDING = re.compile(r"(let|const|static)\s+(?:mut\s+)?(\w+)\s*([:=])")
FUNCTION = re.compile(r"fn\s+(\w+)\s*(?:<[^(]*>)?\s*(\()")
TUPLE = re.compile(r"let\s+(\()")
TYPE = re.compile(r"(struct|enum|trait|type)\s+(\w+)")
IMPL = re.compile(r"impl\b([^{;]*)(\{)")
USE = re.compile(r"use\s+([^;]+);")
# What can stand between the item before and an `impl` or `use`; anything else makes it a type or a longer name.
ITEM_START = re.compile(r"(?:\s*#!?\[[^\n]*\])*\s*(?:unsafe\s+|pub(?:\([^)]*\))?\s+)?")
ITEM_NAME = re.compile(r"(?:fn|struct|enum|trait|type)\s+(\w+)")
TEST_ATTRIBUTE = re.compile(r"[\w:]*test\w*\b")
CLOSURE = re.compile(r"let\s+(\w+)\s*=\s*(?:async\s+)?(?:move\s+)?\|([^|]*)\|\s*(?:async\s+)?(?:move\s+)?")
LOOP = re.compile(r"for\s+([^{};]*?)\s+in\s+")
PARAMETER = re.compile(r"\s*(?:mut\s+)?(\w+)\s*(?::\s*|$)")
REQUEST = re.compile(r"(builder|call_raw|call|request|get|post|put|patch|delete)\s*\(")
CHAINED = re.compile(r"\s*\.\s*(\w+)\s*\(")
CALL = re.compile(r"\b([a-z_]\w*)\s*\(")
QUALIFIER = re.compile(r"((?:\w+\s*::\s*)+)$")
POINTER = re.compile(r"(?:&|'\w+\b|mut\b|dyn\b|impl\b|\s)+")
WRAPPER = re.compile(r"(?:\w+::)*(?:Arc|Rc|Box|Option|Result|Inject)\s*<(.*)>$", re.S)
# Methods whose result has the type of what they are called on, for this scan's purpose.
SAME_TYPE = ("clone", "to_owned", "unwrap", "expect", "as_ref")
TEXT = re.compile(r"\b(?:str|String|Display|Cow|Method)\b")
METHOD = re.compile(r"(?:\w+::)*Method::([A-Z]+)")
FORMAT = re.compile(r"(?:\w+::)*format!\s*\(")
FUNCTION_CALL = re.compile(r"((?:\w+::)*\w+)\s*\(")
DERIVED = re.compile(r"(?:[\w:]+\(\s*&?\s*)?([a-z_]\w*)\s*(?:[.\[]|\)|$)")
ARRAY = re.compile(r"(?:vec!\s*)?\[")
NAMED = re.compile(r"(\w+)\s*=(?!=)")
UNCHANGED = re.compile(r"\s*\.\s*(?:as_str|as_ref|clone|to_owned|to_string|into|iter|into_iter)\s*\(\s*\)$")
PLACEHOLDER = re.compile(r"\{\{|\}\}|\{([^{}:]*)(?::[^{}]*)?\}")
STRING_ESCAPE = re.compile(r"\\(\n\s*|.)", re.S)

Span = tuple[int, int]
Binding = collections.namedtuple("Binding", "start end at kind value")
Loop = collections.namedtuple("Loop", "pattern source body")
Site = collections.namedtuple("Site", "at method path")
HelperCall = collections.namedtuple("HelperCall", "at opened function on_receiver")
Use = collections.namedtuple("Use", "start end name path")
# A module's own block: a whole file (`start` -1) or an inline `mod`, with the inline modules' names down to it.
Module = collections.namedtuple("Module", "file start end inline")
# A type as written, with the place whose imports its names use.
Type = collections.namedtuple("Type", "file at text")
# An `impl` block's span, the type it is for and its trait, if any.
Impl = collections.namedtuple("Impl", "start end type trait")


class Function:
    """A function or closure: its parameters' names and types, its body, its return type and the `impl` it is in."""

    def __init__(self, file: "RustFile", parameters: list[tuple[str, str]], body: Span, returns: str, owner: Impl | None):
        self.file, self.body, self.returns, self.owner = file, body, returns, owner
        self.parameters = [name for name, _ in parameters]
        self.types = dict(parameters)


class Frame:
    """The values known at one call: the enclosing helper's arguments and each enclosing loop's current element."""

    def __init__(self, arguments: dict | None = None, elements: dict | None = None):
        self.arguments, self.elements = arguments or {}, elements or {}


class RustFile:
    """One Rust source with its comments, strings and characters blanked in `code`, position for position. A file that
    two crates declare, as integration tests share `tests/support/mod.rs`, is two of these, as it is to Rust: `names` is
    the module this one is, so `super` and `crate` lead to the crate that declares it."""

    def __init__(self, path: Path, text: str):
        self.path, self.text = path, text
        self.names: tuple[str, ...] = ()
        self.tests: list[Span] = []
        self.code = blank(text)
        self.close: dict[int, int] = {}
        self.open: dict[int, int] = {}
        self.blocks: list[int] = []
        self.parent: dict[int, int | None] = {}
        self.loops: list[Loop] = []
        self.impls: list[Impl] = []
        self.bindings: dict[str, list[Binding]] = collections.defaultdict(list)
        self.sites: list[Site] = []
        self.calls: list[HelperCall] = []
        self.spans: list[Span] = []
        self.rest_parsed = False
        for m in CONSTANT.finditer(self.code):
            self.bindings[m.group(1)].append(Binding(-1, len(self.code), m.end(), "text", m.span(2)))

    @functools.cached_property
    def mods(self) -> list[tuple[int, int, str]]:
        """Each inline module's block and name, outer before inner."""
        return [(m.start(2), matching(self.code, m.start(2)), m.group(1)) for m in MODULE.finditer(self.code)
                if m.group(2) == "{"]

    @functools.cached_property
    def uses(self) -> list[Use]:
        """Each name a `use` brings in, with `*` for all of a module's, and the block it is written in."""
        return [Use(*self.block(m.start(1)), name, path) for m in USE.finditer(self.code) if self.starts_item(m.start())
                for name, path in imports(m.group(1))]

    @functools.cached_property
    def item_names(self) -> set[str]:
        return set(ITEM_NAME.findall(self.code))

    @functools.cached_property
    def named_calls(self) -> dict[str, list[Span]]:
        """Name -> each `name(` in test code: where the name starts and where its bracket opens."""
        found = collections.defaultdict(list)
        for span in self.spans:
            for m in CALL.finditer(self.code, *span):
                found[m.group(1)].append((m.start(), m.end() - 1))
        return found

    def starts_item(self, at: int) -> bool:
        before = max(self.code.rfind(end, 0, at) for end in ";{}\n")
        return bool(ITEM_START.fullmatch(self.code, before + 1, at))

    def block(self, at: int) -> Span:
        """`scope`, also for the part of a file whose brackets were not read: its module's block."""
        start, end = self.scope(at)
        module = self.module(at)
        return (module.start, module.end) if start < module.start else (start, end)

    @functools.cached_property
    def whole(self) -> Module:
        return Module(self, -1, len(self.code), ())

    def module(self, at: int) -> Module:
        if not self.mods:
            return self.whole
        inside = [mod for mod in self.mods if mod[0] < at <= mod[1]]
        start, end = inside[-1][:2] if inside else (-1, len(self.code))
        return Module(self, start, end, tuple(name for _, _, name in inside))

    def parse(self, spans: list[Span]) -> None:
        for span in spans:
            self.match_brackets(span)
        self.blocks.sort()
        for span in spans:
            self.bind_names(span)

    def parse_rest(self) -> None:
        """Reads the code outside the test spans too, for a signature that a test uses."""
        if not self.rest_parsed:
            self.rest_parsed = True
            edges = [0, *(edge for start, end in self.spans for edge in (start, end + 1)), len(self.code)]
            self.parse([(a, b) for a, b in zip(edges[::2], edges[1::2]) if a < b])

    def match_brackets(self, span: Span) -> None:
        opened, blocks = [], []
        for m in BRACKET.finditer(self.code, *span):
            at, bracket = m.start(), m.group()
            if bracket in "([{":
                opened.append(at)
                if bracket == "{":
                    self.parent[at] = blocks[-1] if blocks else None
                    self.blocks.append(at)
                    blocks.append(at)
            elif opened:
                start = opened.pop()
                self.close[start] = at
                self.open[at] = start
                if bracket == "}" and blocks:
                    blocks.pop()

    # Positions. Every span ends before its closing bracket or separator.

    def scope(self, at: int) -> Span:
        """The innermost block around a position; the whole file outside every block."""
        i = bisect.bisect_left(self.blocks, at) - 1
        block = self.blocks[i] if i >= 0 else None
        while block is not None and self.close.get(block, len(self.code)) < at:
            block = self.parent[block]
        return (-1, len(self.code)) if block is None else (block, self.close.get(block, len(self.code)))

    def until(self, stops: str, at: int, end: int | None = None) -> int:
        """The next of `stops`, or the bracket that closes the current one, skipping every bracketed part."""
        end = len(self.code) if end is None else end
        find = STOPS[stops]
        while m := find.search(self.code, at, end):
            if m.group() in stops or m.group() in ")]}":
                return m.start()
            at = self.close.get(m.start(), end) + 1
        return end

    def split(self, start: int, end: int) -> list[Span]:
        """The comma-separated parts of a span."""
        parts = []
        while start < end:
            stop = self.until(",", start, end)
            part = self.trim(start, stop)
            if part[0] < part[1]:
                parts.append(part)
            start = stop + 1
        return parts

    def arguments(self, opened: int) -> list[Span]:
        return self.split(opened + 1, self.close.get(opened, opened))

    def trim(self, start: int, end: int, prefix: str = "") -> Span:
        code = self.code
        while start < end and (code[start].isspace() or code[start] in prefix):
            start += 1
        while end > start and code[end - 1].isspace():
            end -= 1
        return start, end

    def expression(self, span: Span) -> Span:
        """An expression without the borrows and conversions that keep its value."""
        start, end = self.trim(*span, prefix="&*")
        while self.code[end - 1:end] == ")" and (m := UNCHANGED.search(self.code[max(start, end - 40):end])):
            end -= m.end() - m.start()
        return start, end

    def receiver(self, dot: int) -> Span:
        """The expression a method is called on, from its first name to the dot."""
        start = dot
        while True:
            at, stop = self.name_before(start)
            while at == stop and at and self.code[at - 1] in ")]?":
                at, stop = self.name_before(at - 1 if self.code[at - 1] == "?" else self.open.get(at - 1, 0))
            if at == start:
                return start, dot
            separator, before = self.access(at)
            if not separator:
                return at, dot
            start = before

    def name_before(self, at: int, start: int = 0) -> Span:
        """The name that ends at a position; empty when none does."""
        end = at
        while end > start and self.code[end - 1].isspace():
            end -= 1
        at = end
        while at > start and (self.code[at - 1].isalnum() or self.code[at - 1] == "_"):
            at -= 1
        return at, end

    def access(self, at: int, start: int = 0) -> tuple[str, int]:
        """How a name at a position is reached, `.`, `::` or nothing, and where that begins."""
        end = at
        while end > start and self.code[end - 1].isspace():
            end -= 1
        for separator in (".", "::"):
            if self.code.endswith(separator, start, end):
                return separator, end - len(separator)
        return "", at

    # Names

    def bind_names(self, span: Span) -> None:
        code = self.code
        for m in filter(lambda m: self.starts_item(m.start()), IMPL.finditer(code, *span)):
            type_, trait = implemented(m.group(1))
            self.impls.append(Impl(m.start(2), self.close.get(m.start(2), len(code)), type_, trait))
        for m in TYPE.finditer(code, *span):
            if self.starts_item(m.start()):
                # The fields' bracket, or the end of an alias or a type without fields.
                body = self.until("={;(" if m.group(1) == "struct" else "={;", m.end())
                self.bindings[m.group(2)].append(Binding(*self.scope(m.start()), m.start(), "type", (m.group(1), body)))
        for m in BINDING.finditer(code, *span):
            if CLOSURE.match(code, m.start()):
                continue  # bound as a function below
            equals = m.start(3) if m.group(3) == "=" else self.until("=;", m.end())
            if code[equals:equals + 1] == "=":
                value = self.trim(equals + 1, self.until(";", equals + 1))
                kind = "let" if m.group(1) == "let" else "const"
                declared = code[m.end():equals].strip() if m.group(3) == ":" else ""
                # A `let` is known only after its own value, which can use an earlier binding of the same name.
                self.bindings[m.group(2)].append(Binding(*self.scope(m.start()), value[1], kind, (value, declared)))
        for m in TUPLE.finditer(code, *span):
            pattern = (m.start(1), self.close.get(m.start(1), m.start(1)) + 1)
            equals = self.until("=;", pattern[1])
            if code[equals:equals + 1] == "=":
                value = self.trim(equals + 1, self.until(";", equals + 1))
                self.bind_pattern(pattern, Binding(*self.scope(m.start()), value[1], "tuple", (pattern, value)))
        for m in FUNCTION.finditer(code, *span):
            closed = self.close.get(m.start(2), len(code)) + 1
            body = self.until("{;", closed)
            if code[body:body + 1] == "{":
                returns = code[closed:body].partition("->")[2].partition(" where ")[0].strip()
                whole = (body + 1, self.close.get(body, len(code)))
                self.bind_function(m, self.arguments(m.start(2)), whole, returns)
                if self.is_test(m.start()):
                    self.tests.append(whole)
        for m in CLOSURE.finditer(code, *span):
            self.bind_function(m, self.split(*m.span(2)), self.trim(m.end(), self.until(";", m.end())), "")
        for m in LOOP.finditer(code, *span):
            body = self.until("{", m.end())
            if code[body:body + 1] == "{":
                loop = Loop(self.trim(*m.span(1)), self.trim(m.end(), body), body)
                self.loops.append(loop)
                self.bind_pattern(m.span(1), Binding(body, self.close.get(body, len(code)), body, "loop", loop))

    def is_test(self, at: int) -> bool:
        """Whether the `fn` at a position has a `#[test]` attribute, or a framework's such as `#[laravel::test]`."""
        start, end = self.name_before(at)
        while start < end and self.code[start:end] in ("async", "unsafe", "pub", "const"):
            start, end = self.name_before(start)
        while self.code[end - 1:end] == "]" and (opened := self.open.get(end - 1)):
            if TEST_ATTRIBUTE.match(self.code, opened + 1):
                return True
            _, end = self.name_before(opened - 1)
        return False

    def bind_pattern(self, pattern: Span, binding: Binding) -> None:
        for name in set(re.findall(r"\b[a-z_]\w*", self.code[slice(*pattern)])):
            self.bindings[name].append(binding)

    def bind_function(self, m: re.Match, parts: list[Span], body: Span, returns: str) -> None:
        parameters, generics = [], 0
        for start, end in parts:
            text = self.code[start:end]
            if generics:  # a comma inside `<...>` splits a type, not two parameters
                parameters[-1] = (parameters[-1][0], f"{parameters[-1][1]}, {text}")
            elif named := PARAMETER.match(text):
                parameters.append((named.group(1), text[named.end():]))
            else:
                parameters.append(("self" if text.endswith("self") else "_", ""))
            generics += text.count("<") - text.replace("->", "").count(">")
        scope = self.scope(m.start())
        owner = next((impl for impl in self.impls if impl.start == scope[0]), None)
        function = Function(self, parameters, body, returns, owner)
        self.bindings[m.group(1)].append(Binding(*scope, m.start(), "method" if owner else "fn", function))
        for name in function.parameters:
            self.bindings[name].append(Binding(body[0] - 1, body[1], body[0] - 1, "parameter", function))

    def lookup(self, name: str, at: int, module: Module) -> Binding | None:
        """What a name means at a position from its enclosing blocks, up to its module's: the innermost block's last
        binding before it. An `impl`'s functions need a receiver or a type, so they are not names."""
        known = [b for b in self.bindings.get(name, ()) if b.start <= at <= b.end and b.start >= module.start
                 and b.kind != "method" and (b.at < at or b.kind in ITEMS)]
        return max(known, key=lambda b: (b.start, b.at), default=None)

    def self_type(self, at: int) -> str | None:
        return max(((impl.start, impl.type) for impl in self.impls if impl.start < at < impl.end), default=(0, None))[1]

    # Requests

    def built(self, at: int, opened: int) -> Site | None:
        method, path = "GET", None
        while opened in self.close and (link := CHAINED.match(self.code, self.close[opened] + 1)):
            opened = link.end() - 1
            arguments = self.arguments(opened)
            if arguments and link.group(1) == "method":
                method = arguments[0]
            elif arguments and link.group(1) == "uri":
                path = arguments[0]
        return Site(at, method, path) if path else None

    def requests_in(self, span: Span) -> tuple[list[Site], list[HelperCall]]:
        """The requests written in a span, and the calls there of helpers that make one."""
        return tuple(found[bisect.bisect_left(found, span[0], key=lambda f: f.at):
                           bisect.bisect_left(found, span[1], key=lambda f: f.at)] for found in (self.sites, self.calls))


# What a module holds for others to name. `text` is a constant seen in code whose blocks were not read.
ITEMS = ("const", "fn", "type", "text")
STOPS = {stops: re.compile(rf"[{stops}()\[\]{{}}]") for stops in (",", ";", "=;", "{;", "{", "={;", "={;(")}


def blank(text: str) -> str:
    """The code alone: a string keeps its quotes, everything else in a literal or a comment is a space."""
    out, at = [], 0
    while m := LITERAL.search(text, at):
        start, end = m.span()
        out.append(text[at:start])
        if m.group() == "/*":
            depth = 1
            while depth and (n := BLOCK_COMMENT.search(text, end)):
                depth += 1 if n.group() == "/*" else -1
                end = n.end()
            end = len(text) if depth else end
        spaces = " " * (end - start - 2)
        out.append(f'"{spaces}"' if text[start] in '"rb' else f" {spaces} ")
        at = end
    return "".join(out) + text[at:]


def literal(text: str) -> str:
    if text[0] != '"':
        return text[text.index('"') + 1:text.rindex('"')]
    return STRING_ESCAPE.sub(lambda m: "" if m.group(1)[0] == "\n" else m.group(1), text[1:-1])


def imports(tree: str, prefix: tuple[str, ...] = ()) -> list[tuple[str, tuple[str, ...]]]:
    """`a::{b, c as d}` -> (`b`, a::b), (`d`, a::c)."""
    head, brace, inner = tree.strip().partition("{")
    path = prefix + tuple(re.findall(r"\w+|\*", head.partition(" as ")[0]))
    if brace:
        return [found for part in split_text(inner.rpartition("}")[0]) for found in imports(part, path)]
    if path[-1:] == ("self",) and len(path) > 1 and prefix:
        path = path[:-1]
    alias = re.search(r"\bas\s+(\w+)", head)
    return [(alias.group(1) if alias else path[-1], path)] if path else []


def implemented(head: str) -> tuple[str, str | None]:
    """The type and the trait of `impl<..> Trait for Type where ..`."""
    depth, start, trait = 0, 0, None
    for m in re.finditer(r"->|[<>]|\bfor\b|\bwhere\b", head):
        if m.group() in "<>":
            depth += 1 if m.group() == "<" else -1
            if not depth and not start and head.lstrip().startswith("<"):
                start = m.end()  # past the generics of the `impl` itself
        elif m.group() == "for" and not depth:
            start, trait = m.end(), head[start:m.start()].strip()
        elif m.group() == "where" and not depth:
            return head[start:m.start()].strip(), trait
    return head[start:].strip(), trait


def split_text(text: str) -> list[str]:
    """The comma-separated parts of a type or an import, skipping those inside brackets."""
    parts, depth = [""], 0
    for c in text.replace("->", "  "):
        depth += (c in "<([{") - (c in ">)]}")
        if c == "," and not depth:
            parts.append("")
        else:
            parts[-1] += c
    return [p.strip() for p in parts if p.strip()]


class RouteCalls:
    """The requests in the test code of `crates`, the crates that register the Hub's routes."""

    def __init__(self, root: Path, crates: set[str]):
        self.root = root
        folders = [root / "crates/hub/tests", *(root / "crates" / c / "src" for c in {*crates, SUPPORT_CRATE})]
        self.sources = {p: p.read_text() for p in sorted(p for folder in folders for p in folder.rglob("*.rs"))}
        self.crates = {f"orbit_{c.replace('-', '_')}": c for c in {*crates, SUPPORT_CRATE}}
        self.files: dict[Path, RustFile] = {}
        self.declared: dict[Path, list[tuple[Path, int, str]]] = collections.defaultdict(list)
        self.items: dict[tuple, tuple[RustFile, Binding] | None] = {}
        self.resolving: set[tuple] = set()
        self.support: set[Path] = set()
        self.spans = self.test_spans()
        # Known only now that every `mod` in test code was read.
        self.names: dict[Path, list[tuple[str, ...]]] = {}
        self.modules: dict[tuple[str, ...], Path] = {}
        self.units: dict[tuple[Path, tuple[str, ...]], RustFile] = {}
        for path in self.sources:
            for names in self.module_names(path):
                self.modules.setdefault(names, path)
        self.read = []
        for path in [*self.spans, *sorted(self.support - self.spans.keys())]:
            for names in self.module_names(path):
                file = self.unit(path, names)
                file.spans = self.spans.get(path) or [(0, len(file.code))]
                file.parse(file.spans)
                self.read.append(file)
        self.methods: dict[str, list[Function]] = collections.defaultdict(list)
        for file in self.read:
            for name, bindings in file.bindings.items():
                self.methods[name] += [b.value for b in bindings if b.kind == "method"]
        for file in self.read:
            for span in file.spans:
                self.find_sites(file, span)
        self.find_helper_calls()

    def file(self, path: Path) -> RustFile:
        if path not in self.files:
            self.files[path] = RustFile(path, self.sources[path])
        return self.files[path]

    def unit(self, path: Path, names: tuple[str, ...]) -> RustFile:
        """A file as the one module of that name."""
        if (path, names) not in self.units:
            file = self.file(path)
            if file.names:
                file = RustFile(path, self.sources[path])
            file.names = names
            self.units[path, names] = file
        return self.units[path, names]

    def module_names(self, path: Path) -> list[tuple[str, ...]]:
        """A file's modules: where test code declares it, or else where it lies. The first name is its crate."""
        if path not in self.names:
            self.names[path] = []
            for parent, at, name in self.declared.get(path, ()):
                inline = tuple(mod for start, end, mod in self.file(parent).mods if start < at < end)
                self.names[path] += [names + inline + (name,) for names in self.module_names(parent)]
            if not self.names[path]:
                crate, folder, *inner = path.relative_to(self.root / "crates").with_suffix("").parts
                if folder == "tests":  # each file or folder there is a crate of its own
                    crate = "/".join((crate, folder, inner.pop(0)))
                self.names[path] = [(crate, *inner[:-1], *(n for n in inner[-1:] if n not in ("mod", "lib", "main")))]
        return self.names[path]

    def crate_root(self, path: Path) -> bool:
        return path.name in ("lib.rs", "main.rs") or path.parent == self.root / "crates/hub/tests"

    def test_spans(self) -> dict[Path, list[Span]]:
        """Test file -> its test code: all of it, or its inline `#[cfg(test)]` modules."""
        whole, inline = set(), collections.defaultdict(list)
        depth = len(self.root.parts) + 1  # past `crates`
        for path, text in self.sources.items():
            folders = path.parts[depth:-1]
            if path.name.endswith("_tests.rs") or path.name == "tests.rs" or "tests" in folders[1:]:
                whole.add(path)
            elif folders[0] == SUPPORT_CRATE:
                self.support.add(path)
            elif "#[cfg(test)]" in text or SUPPORT_FEATURE in text:
                file = self.file(path)
                for m, attributes in modules(file):
                    if SUPPORT_FEATURE in attributes and m.group(2) == ";":
                        self.support |= self.declares(path, m, attributes)
                    if "#[cfg(test)]" not in attributes or any(start < m.start() < end for start, end in inline[path]):
                        continue
                    if m.group(2) == ";":
                        whole |= self.declares(path, m, attributes)
                    else:
                        inline[path].append((m.start(2), matching(file.code, m.start(2))))
        queue = sorted(whole)
        while queue:
            path = queue.pop()
            if "mod" in self.sources[path]:
                for m, attributes in modules(self.file(path)):
                    new = self.declares(path, m, attributes) - whole if m.group(2) == ";" else set()
                    whole |= new
                    queue += sorted(new)
        spans = {}
        for path in sorted(whole | set(inline)):
            if path.name not in ROUTE_PROBES:
                spans[path] = [(0, len(self.sources[path]))] if path in whole else inline[path]
                self.file(path)
        return spans

    def declares(self, path: Path, m: re.Match, attributes: str) -> set[Path]:
        """The file that `mod name;` in `path` reads."""
        name = m.group(1)
        folder = path.parent if self.crate_root(path) or path.name == "mod.rs" else path.with_suffix("")
        inline = [mod for start, end, mod in self.file(path).mods if start < m.start() < end]
        if placed := MODULE_PATH.search(attributes):
            files = {Path(os.path.normpath((folder.joinpath(*inline) if inline else path.parent) / placed.group(1)))}
        else:
            files = {folder.joinpath(*inline, f"{name}.rs"), folder.joinpath(*inline, name, "mod.rs")}
        files &= self.sources.keys()
        for file in files:
            if (path, m.start(), name) not in self.declared[file]:
                self.declared[file].append((path, m.start(), name))
        return files

    # Names, as Rust resolves them.

    def find(self, file: RustFile, name: str, at: int) -> tuple[RustFile, Binding] | None:
        """What a name means at a position: its blocks' bindings, or what a `use` in them imports."""
        module = file.module(at)
        binding = file.lookup(name, at, module)
        if binding and binding.kind != "text":
            return file, binding
        for start in sorted({u.start for u in file.uses if module.start < u.start <= at <= u.end}, reverse=True):
            if found := self.imported(file, start, name):
                return found
        return self.item(module, name)

    def item(self, module: Module, name: str) -> tuple[RustFile, Binding] | None:
        """The constant, function or type a module holds under a name, its own or imported."""
        key = (module.file, module.start, name)
        if key in self.items or key in self.resolving:  # an import that leads back here finds nothing more
            return self.items.get(key)
        self.resolving.add(key)
        found = self.own(module, name) or self.imported(module.file, module.start, name)
        self.resolving.remove(key)
        if found or not self.resolving:  # within a circle of imports, a miss is only partial
            self.items[key] = found
        return found

    def own(self, module: Module, name: str) -> tuple[RustFile, Binding] | None:
        file = module.file
        for _ in range(2):
            held = [b for b in file.bindings.get(name, ()) if b.start == module.start and b.kind in ITEMS]
            if held:
                return file, held[0]
            if file.rest_parsed or name not in file.item_names:
                return None
            file.parse_rest()
        return None

    def imported(self, file: RustFile, start: int, name: str) -> tuple[RustFile, Binding] | None:
        """What the `use` items of one block import under a name. A named import hides a glob's."""
        uses = [u for u in file.uses if u.start == start]
        for u in [u for u in uses if u.name == name] + [u for u in uses if u.name == "*"]:
            if (module := self.walk(file, u.start + 1, u.path[:-1])) and (found := self.item(module, name if u.name == "*"
                                                                                             else u.path[-1])):
                return found
        return None

    def at_path(self, file: RustFile, at: int, path: tuple[str, ...]) -> tuple[RustFile, Binding] | None:
        """What `a::b::name` means at a position."""
        if len(path) == 1:
            return self.find(file, path[0], at)
        module = self.walk(file, at, path[:-1])
        return self.item(module, path[-1]) if module else None

    def walk(self, file: RustFile, at: int, path: tuple[str, ...], depth: int = 0) -> Module | None:
        """The module a path names at a position."""
        module = here = file.module(at)
        full = lambda m: m.file.names + m.inline  # noqa: E731
        for i, name in enumerate(path):
            if name == "crate":
                module = self.module_named(full(here)[:1])
            elif name == "super":
                module = self.module_named(full(module)[:-1])
            elif name != "self":
                inner = self.child(module, name, depth, at if i == 0 else None)
                module = inner or (self.module_named((self.crates[name],)) if i == 0 and name in self.crates else None)
            if module is None:
                return None
        return module

    def child(self, module: Module, name: str, depth: int, at: int | None) -> Module | None:
        """A module's own module, or the one a `use` in it (or in the blocks around `at`) names."""
        if found := self.module_named(module.file.names + module.inline + (name,)):
            return found
        if depth < MAX_DEPTH:
            file = module.file
            uses = [u for u in file.uses if u.start == module.start or (at and module.start < u.start <= at <= u.end)]
            for u in uses:
                if u.name == name and u.path != (name,):
                    return self.walk(file, u.start + 1, u.path, depth + 1)
            for u in uses:
                source = self.walk(file, u.start + 1, u.path[:-1], depth + 1) if u.name == "*" else None
                if source and source != module and (found := self.child(source, name, depth + 1, None)):
                    return found
        return None

    def module_named(self, names: tuple[str, ...]) -> Module | None:
        """A module by its full name: a file's, or an inline module in the file of the longest such name."""
        for size in range(len(names), 0, -1):
            if path := self.modules.get(names[:size]):
                file = self.unit(path, names[:size])
                if size == len(names):
                    return file.whole
                inline = (file.module(start + 1) for start, _, _ in file.mods)
                return next((module for module in inline if module.inline == names[size:]), None)
        return None

    # Types, from what the source declares: a parameter, an annotation, a signature, a field.

    def type_of(self, file: RustFile, span: Span, depth: int = 0) -> Type | None:
        start, end = file.trim(*span, prefix="&*")
        while end > start and (file.code[end - 1] == "?" or file.code.endswith(".await", start, end)):
            end = file.trim(start, end - (1 if file.code[end - 1] == "?" else 6))[1]
        if start >= end or depth > MAX_DEPTH:
            return None
        depth += 1
        opened = file.open.get(end - 1)
        if opened == start:
            return self.type_of(file, (start + 1, end - 1), depth) if file.code[start] == "(" else None
        at, stop = file.name_before(end if opened is None else opened, start)
        if at == stop:
            return None
        name, (separator, before) = file.code[at:stop], file.access(at, start)
        if opened is not None and file.code[opened] == "{":
            return Type(file, start, file.code[start:opened].strip())
        if separator == ".":
            owner = (start, before)
            if opened is None:
                return self.field(self.type_of(file, owner, depth), name)
            if name in SAME_TYPE:
                return self.type_of(file, owner, depth)
            on = self.type_of(file, owner, depth)
            if name == "create" and on and self.path_of(on)[-1:] == ("ApplicationBuilder",):
                return Type(on.file, on.at, "Application")
            return self.returned_type(self.method(file, at, on, name))
        path = tuple(re.findall(r"\w+", file.code[start:stop]))
        found = self.at_path(file, start, path)
        if found and found[1].kind == "type":  # a unit struct, or a tuple struct's constructor
            return Type(file, start, "::".join(path))
        if opened is not None:
            if name == "clone" and len(path) > 1:
                return self.type_of(file, (opened + 1, end - 1), depth)
            return self.returned_type(self.function(file, path, start))
        if path == ("self",):
            owner = file.self_type(start)
            return Type(file, start, owner) if owner else None
        return self.declared_type(*found, name, depth) if found else None

    def declared_type(self, file: RustFile, binding: Binding, name: str, depth: int) -> Type | None:
        if binding.kind == "parameter" and binding.value.types.get(name):
            return Type(file, binding.at, binding.value.types[name])
        if binding.kind in ("let", "const"):
            value, declared = binding.value
            return Type(file, value[0], declared) if declared else self.type_of(file, value, depth)
        if binding.kind == "tuple":
            pattern, value = binding.value
            if element := taken(file, pattern, name, file, value):
                return self.type_of(*element, depth)
            whole = self.type_of(file, value, depth)
            names = [file.code[slice(*part)].removeprefix("mut ").strip() for part in file.arguments(pattern[0])]
            if whole and whole.text.startswith("(") and name in names:
                types = split_text(whole.text[1:-1])
                return whole._replace(text=types[names.index(name)]) if len(types) == len(names) else None
        return None

    def returned_type(self, function: Function | None) -> Type | None:
        if not function or not function.returns:
            return None
        text = re.sub(r"\bSelf\b", function.owner.type if function.owner else "Self", function.returns)
        return Type(function.file, function.body[0], text)

    def path_of(self, type_: Type) -> tuple[str, ...]:
        """The path of a type without references, smart pointers and generics, with a `use .. as` undone."""
        text = type_.text
        while True:
            text = text[m.end():] if (m := POINTER.match(text)) else text
            if not (m := WRAPPER.match(text.strip())):
                break
            text = split_text(m.group(1))[0]
        path = tuple(re.findall(r"\w+", text.partition("<")[0]))
        if len(path) == 1:
            path = next((u.path for u in type_.file.uses if u.name == path[0] and u.start <= type_.at <= u.end), path)
        return path

    def definition(self, type_: Type | None, depth: int = 0) -> tuple[tuple[str, ...], tuple[RustFile, Binding] | None]:
        """A type's path and the item that defines it, behind any alias; no item for another repository's type."""
        path = self.path_of(type_) if type_ else ()
        found = self.at_path(type_.file, type_.at, path) if path else None
        if not found or found[1].kind != "type":
            return path, None
        file, binding = found
        kind, body = binding.value
        if kind == "type" and depth < MAX_DEPTH:
            return self.definition(Type(file, binding.at, file.code[body + 1:file.until(";", body + 1)].strip()), depth + 1)
        return path, found

    def is_application(self, type_: Type) -> bool:
        path, defined = self.definition(type_)
        return path[-1:] == ("Application",) and not defined or path[-1:] == ("HubRequests",)

    def field(self, type_: Type | None, name: str) -> Type | None:
        defined = self.definition(type_)[1]
        if defined and defined[1].value[0] == "struct":
            file, opened = defined[0], defined[1].value[1]
            fields = split_text(file.code[opened + 1:file.close.get(opened, opened)])
            if name.isdigit():
                text = fields[int(name)] if file.code[opened] == "(" and int(name) < len(fields) else ""
                return Type(file, defined[1].at, re.sub(r"^pub(?:\([^)]*\))?\s+", "", text)) if text else None
            for part in fields:
                if m := re.search(rf"(?:^|\s){name}\s*:\s*", part):
                    return Type(file, defined[1].at, part[m.end():])
        return None

    def method(self, file: RustFile, at: int, type_: Type | None, name: str) -> Function | None:
        """The method a call at a position finds on a type: from an `impl` for the type's own definition, whose trait, if
        it has one, is in scope there."""
        path, defined = self.definition(type_)
        if not path:
            return None
        beside = [b.value for b in defined[0].bindings.get(name, ()) if b.kind == "method"] if defined else []
        # A type's own method hides a trait's.
        for function in sorted(dict.fromkeys(self.methods.get(name, []) + beside), key=lambda f: bool(f.owner.trait)):
            impl = function.owner
            owner, owned = self.definition(Type(function.file, impl.start, impl.type))
            if owned == defined and (defined or owner[-1:] == path[-1:]) and self.in_scope(file, at, function.file, impl):
                return function
        return None

    def in_scope(self, file: RustFile, at: int, source: RustFile, impl: Impl) -> bool:
        trait = self.definition(Type(source, impl.start, impl.trait))[1] if impl.trait else None
        if not trait:
            return True
        name = impl.trait.partition("<")[0].rpartition("::")[2].strip()
        names = {name} | {u.name for u in file.uses if u.path[-1] == name and u.start <= at <= u.end}
        return any(self.find(file, name, at) == trait for name in names)

    def function(self, file: RustFile, path: tuple[str, ...], at: int) -> Function | None:
        """The function that `path(..)` calls: a module's, or a type's."""
        found = self.at_path(file, at, path)
        if found and found[1].kind == "fn":
            return found[1].value
        if len(path) > 1 and path[-2][:1].isupper():
            owner = file.self_type(at) if path[-2] == "Self" else "::".join(path[:-1])
            return self.method(file, at, Type(file, at, owner), path[-1]) if owner else None
        return None

    def called(self, file: RustFile, at: int, name: str) -> tuple[Function | None, bool]:
        """The function that `name(` at a position calls, and whether it is a method on a receiver."""
        separator, before = file.access(at)
        if separator == ".":
            return self.method(file, at, self.type_of(file, file.receiver(before)), name), True
        path = QUALIFIER.search(file.code, max(0, at - 120), at) if separator else None
        return self.function(file, (*re.findall(r"\w+", path.group(1) if path else ""), name), at), False

    # Requests

    def find_sites(self, file: RustFile, span: Span) -> None:
        """Each request written in a span: its position, its method (or the expression of it) and its path's."""
        for m in REQUEST.finditer(file.code, *span):
            name, at, opened, site = m.group(1), m.start(), m.end() - 1, None
            if file.code[at - 1:at].isalnum() or file.code[at - 1:at] == "_":
                continue  # the end of a longer name, such as `mcp_call`
            separator, before = file.access(at)
            if name == "builder":
                if file.code.endswith("Request::", 0, at):
                    site = file.built(at, opened)
            elif name in ("call", "call_raw"):
                arguments = file.arguments(opened) if separator != "." else []
                if len(arguments) > 2 and not file.code.endswith("fn ", 0, at):
                    # The Hub's own `call`, unless test code here defines or imports another.
                    function = self.called(file, at, name)[0]
                    if not function or function.file.path not in self.spans:
                        site = Site(at, arguments[1], arguments[2])
            elif separator == ".":
                arguments = file.arguments(opened)
                if len(arguments) == (2 if name == "request" else 1) and self.on_application(file, before, name):
                    site = Site(at, *arguments) if name == "request" else Site(at, name.upper(), arguments[0])
            if site:
                file.sites.append(site)

    def on_application(self, file: RustFile, dot: int, name: str) -> bool:
        """Whether a method is called on the application. A receiver without a declared type is one only by the name every
        test gives it, or when `request` is given an HTTP method."""
        receiver = file.receiver(dot)
        if type_ := self.type_of(file, receiver):
            return self.is_application(type_)
        return name == "request" or file.code[slice(*file.name_before(receiver[1]))] == "app"

    # Values: every text an expression can be, a path or a method's name.

    def values(self, file: RustFile, span: Span, frame: Frame, depth: int = 0) -> list[str]:
        start, end = file.expression(span)
        code = file.code[start:end]
        if not code or depth > MAX_DEPTH:
            return [HOLE]
        if code[0] in '"rb' and code[-1] == '"' and code.count('"') == 2:
            return [literal(file.text[start:end])]
        if code.isidentifier():
            return self.named(file, code, start, frame, depth)
        if m := METHOD.fullmatch(code):
            return [m.group(1)]
        if m := FORMAT.match(code) or FUNCTION_CALL.match(code):
            opened = start + m.end() - 1
            if file.close.get(opened) == end - 1:
                if m.re is FORMAT:
                    return self.formatted(file, opened, frame, depth)
                if function := self.function(file, tuple(re.findall(r"\w+", m.group(1))), start):
                    return self.returned(function, self.bound(file, opened, function, frame, depth), depth)
        return self.derived(file, start, code, frame)

    def derived(self, file: RustFile, start: int, code: str, frame: Frame) -> list[str]:
        """An expression this scan cannot read. Text made from a helper's text parameter (`tail.trim()`, `encode(tail)`)
        is as unusable as the parameter until a call binds it, and is not a run-time value when that call's text is
        known."""
        m = DERIVED.match(code)
        found = self.find(file, m.group(1), start) if m and ".await" not in code else None
        if found and found[1].kind == "parameter" and TEXT.search(found[1].value.types.get(m.group(1), "")):
            if frame.arguments.get((found[1].value, m.group(1))) != [HOLE]:
                return [UNBOUND]
        return [HOLE]

    def named(self, file: RustFile, name: str, at: int, frame: Frame, depth: int) -> list[str]:
        owner, binding = self.find(file, name, at) or (file, None)
        if binding is None:
            return [HOLE]
        if binding.kind in ("let", "const"):
            return self.values(owner, binding.value[0], frame, depth + 1)
        if binding.kind == "text":
            return self.values(owner, binding.value, frame, depth + 1)
        if binding.kind == "parameter":
            return frame.arguments.get((binding.value, name), [UNBOUND])
        if binding.kind == "tuple" and (element := taken(owner, binding.value[0], name, owner, binding.value[1])):
            return self.values(*element, frame, depth + 1)
        if binding.kind == "loop" and (owner, binding.value.body) in frame.elements:
            element = taken(owner, binding.value.pattern, name, *frame.elements[owner, binding.value.body])
            return self.values(*element, frame, depth + 1) if element else [HOLE]
        return [HOLE]

    def formatted(self, file: RustFile, opened: int, frame: Frame, depth: int) -> list[str]:
        template, *arguments = file.arguments(opened) or [(opened, opened)]
        if file.code[template[0]] not in '"r':
            return [HOLE]
        text, named, positional = literal(file.text[slice(*template)]), {}, []
        for start, end in arguments:
            if m := NAMED.match(file.code, start, end):
                named[m.group(1)] = (m.end(), end)
            else:
                positional.append((start, end))
        out, at, following = [""], 0, iter(positional)
        for m in PLACEHOLDER.finditer(text):
            name = m.group(1)
            if name is None:
                filled = [m.group()[0]]
            elif name and not name.isdigit() and name not in named:
                filled = self.named(file, name, opened, frame, depth + 1)
            else:
                part = named.get(name) or (next(following, None) if not name else
                                           positional[int(name)] if int(name) < len(positional) else None)
                filled = self.values(file, part, frame, depth + 1) if part else [HOLE]
            out = [done + text[at:m.start()] + value for done in out for value in filled][:MAX_VALUES]
            at = m.end()
        return [done + text[at:] for done in out]

    def returned(self, function: Function, frame: Frame, depth: int) -> list[str]:
        """What a helper that builds a path returns: its last expression."""
        file, (start, end) = function.file, function.body
        while (stop := file.until(";", start, end)) < end:
            start = stop + 1
        return self.values(file, (start, end), frame, depth + 1)

    def bound(self, file: RustFile, opened: int, function: Function, frame: Frame, depth: int = 0,
              on_receiver: bool = False) -> Frame:
        """A helper's frame for one call of it. `value.helper(..)` passes `self` before its arguments."""
        parameters = function.parameters[1:] if on_receiver else function.parameters
        return Frame({(function, name): self.values(file, part, frame, depth + 1)
                      for name, part in zip(parameters, file.arguments(opened))})

    def frames(self, file: RustFile, at: int, frame: Frame) -> list[Frame]:
        """One frame for each combination of the elements of the loops around a position."""
        frames = [frame]
        for loop in file.loops:
            if loop.body < at < file.close.get(loop.body, 0) and (elements := self.elements(file, loop.source)):
                frames = [Frame(f.arguments, {**f.elements, (file, loop.body): e})
                          for f in frames for e in elements][:MAX_FRAMES]
        return frames

    def elements(self, file: RustFile, span: Span, depth: int = 0) -> list[tuple[RustFile, Span]]:
        """The elements of an array written out in place or behind a name."""
        start, end = file.expression(span)
        code = file.code[start:end]
        if m := ARRAY.match(code):
            opened = start + m.end() - 1
            return [(file, part) for part in file.arguments(opened)] if file.close.get(opened) == end - 1 else []
        if code.isidentifier() and depth < MAX_DEPTH and (found := self.find(file, code, start)):
            if found[1].kind in ("let", "const"):
                return self.elements(found[0], found[1].value[0], depth + 1)
        return []

    # Calls

    def find_helper_calls(self) -> None:
        """Each call of a helper that makes a request, itself or through another helper."""
        held = [(name, b.value) for file in self.read for name, bindings in file.bindings.items()
                for b in bindings if b.kind in ("fn", "method")]
        # A `use .. as` anywhere between a helper and its caller gives it another name to look for. Every file that can
        # re-export test code has a `#[cfg(test)]`, so it was read already.
        renames = {(u.path[-1], u.name) for file in list(self.files.values()) for u in file.uses if u.name != u.path[-1]}
        known: set[Function] = set()
        for _ in range(MAX_HELPERS):
            added = [(name, function) for name, function in held
                     if function not in known and any(function.file.requests_in(function.body))]
            helpers, names = {function for _, function in added}, {name for name, _ in added}
            methods = {name for name, function in added if function.owner}
            while renamed := {new for old, new in renames if old in names} - names:
                names |= renamed
            found = [(file, self.helper_calls(file, helpers, names, methods)) for file in self.read]
            for file, calls in found:
                file.calls = sorted(file.calls + calls, key=lambda call: call.at)
            known |= helpers

    def helper_calls(self, file: RustFile, helpers: set[Function], names: set[str], methods: set[str]) -> list[HelperCall]:
        calls = []
        for name in names & file.named_calls.keys():
            for at, opened in file.named_calls[name]:
                if (name in methods or file.access(at)[0] != ".") and not file.code.endswith("fn ", 0, at):
                    function, on_receiver = self.called(file, at, name)
                    if function in helpers:
                        calls.append(HelperCall(at, opened, function, on_receiver))
        return calls

    def requests(self, file: RustFile, span: Span, frame: Frame, helpers: int = MAX_HELPERS):
        """(position, method, path) of each request a span makes, itself or through helpers with their parameters bound."""
        sites, calls = file.requests_in(span)
        for site in sites:
            for f in self.frames(file, site.at, frame):
                paths = [p for p in (v.split("?", 1)[0] for v in self.values(file, site.path, f))
                         if p[:1] == "/" and UNBOUND not in p]
                if paths:
                    methods = [site.method] if isinstance(site.method, str) else self.values(file, site.method, f)
                    yield from ((site.at, method, path) for method in methods if method in VERBS for path in paths)
        for call in calls if helpers else ():
            for f in self.frames(file, call.at, frame):
                bound = self.bound(file, call.opened, call.function, f, on_receiver=call.on_receiver)
                for _, method, path in self.requests(call.function.file, call.function.body, bound, helpers - 1):
                    yield call.at, method, path

    def all(self) -> dict[tuple[str, str], str]:
        """(method, path) -> the first line of a test that requests it."""
        out: dict[tuple[str, str], str] = {}
        for file in self.read:
            for test in sorted(file.tests) if file.path in self.spans else ():
                for at, method, asked in self.requests(file, test, Frame()):
                    if (method, asked) not in out:
                        out[method, asked] = f"{file.path.relative_to(self.root)}:{file.text.count(chr(10), 0, at) + 1}"
        return out


def modules(file: RustFile):
    """Each `mod` item of a file with its attributes' text."""
    for m in MODULE.finditer(file.code):
        start = max(0, m.start() - 200)
        if attributes := ATTRIBUTES.search(file.code[start:m.start()]):
            yield m, file.text[start + attributes.start(1):start + attributes.end(1)]


def matching(code: str, opened: int) -> int:
    depth = 0
    for m in re.compile(r"[{}]").finditer(code, opened):
        depth += 1 if m.group() == "{" else -1
        if not depth:
            return m.start()
    return len(code)


def taken(owner: RustFile, pattern: Span, name: str, file: RustFile, element: Span) -> tuple[RustFile, Span] | None:
    """The part of a loop's element that a name takes: `path` in `(method, path)` over `(Method::GET, "/x")`."""
    start, end = owner.trim(*pattern, prefix="&")
    if owner.code[start:end].removeprefix("mut ") == name:
        return file, element
    begin, _ = file.trim(*element, prefix="&")
    if owner.code[start] == "(" and file.code[begin] == "(":
        for part, value in zip(owner.arguments(start), file.arguments(begin)):
            if found := taken(owner, part, name, file, value):
                return found
    return None


def tested(root: Path, crates: set[str], operations: list[dict]) -> dict[str, str]:
    """Operation id -> the first test line that calls its route. As in the router, a path belongs to the documented path
    it fits with the most fixed segments, and only that path's own methods count."""
    documented: dict[tuple, dict[str, str]] = collections.defaultdict(dict)
    by_length: dict[int, set[tuple]] = collections.defaultdict(set)
    for op in operations:
        segments = tuple(op["path_shape"].split("/"))
        documented[segments][op["method"]] = op["id"]
        by_length[len(segments)].add(segments)
    out: dict[str, str] = {}
    for (method, path), line in RouteCalls(root, crates).all().items():
        asked = path.split("/")
        # Two unknowns in one segment can hide a `/`: `{id}{suffix}` names no path.
        if any(not s or HOLE * 2 in s for s in asked[1:]):
            continue
        fits = [d for d in by_length[len(asked)] if all(s in ("{}", a) for s, a in zip(d, asked))]
        if fits:
            op_id = documented[min(fits, key=lambda d: [s == "{}" for s in d])].get(method)
            if op_id:
                out.setdefault(op_id, line)
    return out
