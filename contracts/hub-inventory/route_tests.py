"""Which Hub operations a Rust test calls over HTTP, read from the test code alone.

`hub_inventory.py check` joins this to the document. Nothing is compiled, and no test is named by hand: a call counts
when one request in test code carries both the operation's method and its path. The scan reads

- test code only: `*_tests.rs`, `tests.rs`, files under a `tests/` folder, `#[cfg(test)]` modules (inline or in their
  own file, with the modules they declare) and `crates/hub/tests`. Comments and `route_inventory_tests.rs`, which
  calls every registered route in one loop, count for nothing;
- these requests: `call`/`call_raw(state, method, path, ..)`, `.request(method, path)`, `app.get(path)` and its
  siblings, and `Request::builder().method(..).uri(..)`;
- the same requests one helper away: a function or closure in test code that makes one of them, with its parameters
  bound to the arguments of each call.

A method or path resolves through literals, `format!`, `const` and `let` bindings, helpers that return a path, and
`for` loops over an array, element by element, so a method stays with its own path. What stays unknown is a HOLE: it
fills a `{parameter}` segment and never a fixed one.
"""

from __future__ import annotations

import bisect
import collections
import os
import re
from pathlib import Path

HOLE = "\0"
ROUTE_PROBES = ("route_inventory_tests.rs",)
VERBS = ("GET", "POST", "PUT", "PATCH", "DELETE")
# Bounds on the values of one expression and on the loop elements tried for one call.
MAX_VALUES, MAX_FRAMES, MAX_DEPTH = 64, 256, 8

LITERAL = re.compile(r'//[^\n]*|/\*|\bb?r(#*)".*?"\1|"[^"\\]*(?:\\.[^"\\]*)*"|\'(?:\\[^\n\']+|\\\'|[^\\\'\n])\'', re.S)
BLOCK_COMMENT = re.compile(r"/\*|\*/")
BRACKET = re.compile(r"[()\[\]{}]")
MODULE = re.compile(r"mod\s+(\w+)\s*([;{])")
ATTRIBUTES = re.compile(r"((?:#\[[^\]]*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?$")
MODULE_PATH = re.compile(r'path\s*=\s*"([^"]+)"')
CONSTANT = re.compile(r"const\s+(\w+)\s*:\s*&(?:'static\s+)?str\s*=\s*(\"[^\"]*\")")
BINDING = re.compile(r"(let|const|static)\s+(?:mut\s+)?(\w+)\s*([:=])")
FUNCTION = re.compile(r"fn\s+(\w+)\s*(?:<[^(]*>)?\s*(\()")
CLOSURE = re.compile(r"let\s+(\w+)\s*=\s*(?:async\s+)?(?:move\s+)?\|([^|]*)\|\s*(?:async\s+)?(?:move\s+)?")
LOOP = re.compile(r"for\s+([^{};]*?)\s+in\s+")
PARAMETER = re.compile(r"\s*(?:mut\s+)?(\w+)\s*(?::|$)")
REQUEST = re.compile(r"(builder|call_raw|call|request|get|post|put|patch|delete)\s*\(")
# What stands before each of those names when it sends a request.
RECEIVER = {"builder": re.compile(r"\bRequest::$"), "call": re.compile(r"(?:^|[^\w.])$"), "request": re.compile(r"\.\s*$"),
            "verb": re.compile(r"\bapp\s*\.\s*$")}
CHAINED = re.compile(r"\s*\.\s*(\w+)\s*\(")
CALL = re.compile(r"\b([a-z_]\w*)\s*\(")
METHOD = re.compile(r"(?:\w+::)*Method::([A-Z]+)")
FORMAT = re.compile(r"(?:\w+::)*format!\s*\(")
FUNCTION_CALL = re.compile(r"(?:\w+::)*(\w+)\s*\(")
ARRAY = re.compile(r"(?:vec!\s*)?\[")
NAMED = re.compile(r"(\w+)\s*=(?!=)")
UNCHANGED = re.compile(r"\s*\.\s*(?:as_str|as_ref|clone|to_owned|to_string|into|iter|into_iter)\s*\(\s*\)$")
PLACEHOLDER = re.compile(r"\{\{|\}\}|\{([^{}:]*)(?::[^{}]*)?\}")
STRING_ESCAPE = re.compile(r"\\(\n\s*|.)", re.S)

Span = tuple[int, int]
Binding = collections.namedtuple("Binding", "start end at kind value")
Loop = collections.namedtuple("Loop", "pattern source body")
Site = collections.namedtuple("Site", "at method path")


class Function:
    """A function or closure: its parameters' names and its body's span."""

    def __init__(self, file: "RustFile", parameters: list[str], body: Span):
        self.file, self.parameters, self.body = file, parameters, body


class Frame:
    """The values known at one call: the enclosing helper's arguments and each enclosing loop's current element."""

    def __init__(self, arguments: dict | None = None, elements: dict | None = None):
        self.arguments, self.elements = arguments or {}, elements or {}


class RustFile:
    """One Rust source with its comments, strings and characters blanked in `code`, position for position."""

    def __init__(self, path: Path, text: str):
        self.path, self.text = path, text
        self.code = blank(text)
        self.module = path.with_suffix("").parts
        self.close: dict[int, int] = {}
        self.blocks: list[int] = []
        self.parent: dict[int, int | None] = {}
        self.loops: list[Loop] = []
        self.bindings: dict[str, list[Binding]] = collections.defaultdict(list)
        self.sites: list[Site] = []
        self.imported: dict[str, tuple | None] = {}

    def parse(self, spans: list[Span]) -> None:
        """Reads the test code in `spans`, and from the rest of the file only its text constants."""
        for m in CONSTANT.finditer(self.code):
            if not any(start <= m.start() < end for start, end in spans):
                self.bindings[m.group(1)].append(Binding(-1, len(self.code), m.end(), "const", m.span(2)))
        for span in spans:
            self.match_brackets(span)
            self.bind_names(span)
        for span in spans:
            self.find_sites(span)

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

    # Names

    def bind_names(self, span: Span) -> None:
        code = self.code
        for m in BINDING.finditer(code, *span):
            if CLOSURE.match(code, m.start()):
                continue  # bound as a function below
            equals = m.start(3) if m.group(3) == "=" else self.until("=;", m.end())
            if code[equals:equals + 1] == "=":
                value = self.trim(equals + 1, self.until(";", equals + 1))
                kind = "let" if m.group(1) == "let" else "const"
                # A `let` is known only after its own value, which can use an earlier binding of the same name.
                self.bindings[m.group(2)].append(Binding(*self.scope(m.start()), value[1], kind, value))
        for m in FUNCTION.finditer(code, *span):
            body = self.until("{;", self.close.get(m.start(2), len(code)) + 1)
            if code[body:body + 1] == "{":
                self.bind_function(m, self.arguments(m.start(2)), (body + 1, self.close.get(body, len(code))))
        for m in CLOSURE.finditer(code, *span):
            self.bind_function(m, self.split(*m.span(2)), self.trim(m.end(), self.until(";", m.end())))
        for m in LOOP.finditer(code, *span):
            body = self.until("{", m.end())
            if code[body:body + 1] == "{":
                loop = Loop(self.trim(*m.span(1)), self.trim(m.end(), body), body)
                self.loops.append(loop)
                for name in set(re.findall(r"\b[a-z_]\w*", m.group(1))):
                    self.bindings[name].append(Binding(body, self.close.get(body, len(code)), body, "loop", loop))

    def bind_function(self, m: re.Match, parameters: list[Span], body: Span) -> None:
        names, generics = [], 0
        for start, end in parameters:
            text = self.code[start:end]
            if not generics:  # a comma inside `<...>` splits a type, not two parameters
                named = PARAMETER.match(text)
                names.append(named.group(1) if named else "self" if text.endswith("self") else "_")
            generics += text.count("<") - text.replace("->", "").count(">")
        function = Function(self, names, body)
        self.bindings[m.group(1)].append(Binding(*self.scope(m.start()), m.start(), "fn", function))
        for name in names:
            self.bindings[name].append(Binding(body[0] - 1, body[1], body[0] - 1, "parameter", function))

    def lookup(self, name: str, at: int) -> Binding | None:
        """What a name means at a position: the innermost block's last binding before it."""
        known = [b for b in self.bindings.get(name, ())
                 if b.start <= at <= b.end and (b.at < at or b.kind in ("const", "fn"))]
        return max(known, key=lambda b: (b.start, b.at), default=None)

    # Requests

    def find_sites(self, span: Span) -> None:
        """Each request written in a span: its position, its method (or the expression of it) and its path's."""
        for m in REQUEST.finditer(self.code, *span):
            name, opened = m.group(1), m.end() - 1
            form = "call" if name == "call_raw" else name if name in RECEIVER else "verb"
            if not RECEIVER[form].search(self.code[max(0, m.start() - 40):m.start()]):
                continue
            arguments, site = self.arguments(opened), None
            if form == "builder":
                site = self.built(m.start(), opened)
            elif form == "verb" and len(arguments) == 1:
                site = Site(m.start(), name.upper(), arguments[0])
            elif form == "request" and len(arguments) == 2:
                site = Site(m.start(), *arguments)
            elif form == "call" and len(arguments) > 2 and not self.lookup(name, m.start()):
                site = Site(m.start(), arguments[1], arguments[2])
            if site:
                self.sites.append(site)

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

    def sites_in(self, span: Span) -> list[Site]:
        return self.sites[bisect.bisect_left(self.sites, (span[0],)):bisect.bisect_left(self.sites, (span[1],))]


STOPS = {stops: re.compile(rf"[{stops}()\[\]{{}}]") for stops in (",", ";", "=;", "{;", "{")}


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


class RouteCalls:
    """The requests in the test code of `crates`, the crates that register the Hub's routes."""

    def __init__(self, root: Path, crates: set[str]):
        self.root = root
        sources = [p for c in crates for p in (root / "crates" / c / "src").rglob("*.rs")]
        self.sources = {p: p.read_text() for p in sorted(sources + list((root / "crates/hub/tests").rglob("*.rs")))}
        self.files: dict[Path, RustFile] = {}
        self.spans = self.test_spans()
        self.declared: dict[str, list[tuple[RustFile, Binding]]] = collections.defaultdict(list)
        for path in self.spans:
            file = self.files[path]
            file.parse(self.spans[path])
            for name, bindings in file.bindings.items():
                self.declared[name] += [(file, b) for b in bindings if b.kind in ("const", "fn")]
        self.helpers = {name for name, found in self.declared.items()
                        if any(b.kind == "fn" and file.sites_in(b.value.body) for file, b in found)}

    def file(self, path: Path) -> RustFile:
        if path not in self.files:
            self.files[path] = RustFile(path, self.sources[path])
        return self.files[path]

    def test_spans(self) -> dict[Path, list[Span]]:
        """Test file -> its test code: all of it, or its inline `#[cfg(test)]` modules."""
        whole, inline = set(), collections.defaultdict(list)
        for path, text in self.sources.items():
            folders = path.relative_to(self.root).parts[2:-1]
            if path.name.endswith("_tests.rs") or path.name == "tests.rs" or "tests" in folders:
                whole.add(path)
            elif "#[cfg(test)]" in text:
                file = self.file(path)
                for m, attributes in modules(file):
                    if "#[cfg(test)]" not in attributes or any(start < m.start() < end for start, end in inline[path]):
                        continue
                    if m.group(2) == ";":
                        whole |= self.module(path, m.group(1), attributes)
                    else:
                        inline[path].append((m.start(2), matching(file.code, m.start(2))))
        queue = list(whole)
        while queue:
            path = queue.pop()
            if "mod" in self.sources[path]:
                for m, attributes in modules(self.file(path)):
                    new = self.module(path, m.group(1), attributes) - whole if m.group(2) == ";" else set()
                    whole |= new
                    queue += new
        spans = {}
        for path in sorted(whole | set(inline)):
            if path.name not in ROUTE_PROBES:
                spans[path] = [(0, len(self.sources[path]))] if path in whole else inline[path]
                self.file(path)
        return spans

    def module(self, path: Path, name: str, attributes: str) -> set[Path]:
        """The file that `mod name;` in `path` reads."""
        if m := MODULE_PATH.search(attributes):
            files = {Path(os.path.normpath(path.parent / m.group(1)))}
        else:
            folder = path.parent if path.name in ("mod.rs", "lib.rs", "main.rs") else path.with_suffix("")
            files = {folder / f"{name}.rs", folder / name / "mod.rs"}
        return {f for f in files if f in self.sources}

    def find(self, file: RustFile, name: str, at: int) -> tuple[RustFile, Binding] | None:
        """What a name means here, or else the constant or function of that name in the nearest test module."""
        if binding := file.lookup(name, at):
            return file, binding
        if name not in file.imported:
            file.imported[name] = max(self.declared.get(name, ()), default=None, key=lambda d: len(
                os.path.commonprefix([d[0].module, file.module])))
        return file.imported[name]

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
                found = self.find(file, m.group(1), start)
                if found and found[1].kind == "fn":
                    return self.returned(found[1].value, self.bound(file, opened, found[1].value, frame, depth), depth)
        return [HOLE]

    def named(self, file: RustFile, name: str, at: int, frame: Frame, depth: int) -> list[str]:
        owner, binding = self.find(file, name, at) or (file, None)
        if binding is None:
            return [HOLE]
        if binding.kind in ("let", "const"):
            return self.values(owner, binding.value, frame, depth + 1)
        if binding.kind == "parameter":
            return frame.arguments.get((binding.value, name), [HOLE])
        if binding.kind == "loop" and (owner.path, binding.value.body) in frame.elements:
            element = taken(owner, binding.value.pattern, name, *frame.elements[owner.path, binding.value.body])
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

    def bound(self, file: RustFile, opened: int, function: Function, frame: Frame, depth: int = 0) -> Frame:
        """A helper's frame for one call of it."""
        parameters = [p for p in function.parameters if p != "self"]
        return Frame({(function, name): self.values(file, part, frame, depth + 1)
                      for name, part in zip(parameters, file.arguments(opened))})

    def frames(self, file: RustFile, at: int, frame: Frame) -> list[Frame]:
        """One frame for each combination of the elements of the loops around a position."""
        frames = [frame]
        for loop in file.loops:
            if loop.body < at < file.close.get(loop.body, 0) and (elements := self.elements(file, loop.source)):
                frames = [Frame(f.arguments, {**f.elements, (file.path, loop.body): e})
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
                return self.elements(found[0], found[1].value, depth + 1)
        return []

    # Calls

    def requests(self, file: RustFile, span: Span, frame: Frame):
        """(position, method, path) of each request written in a span."""
        for site in file.sites_in(span):
            for f in self.frames(file, site.at, frame):
                paths = [p for p in self.values(file, site.path, f) if p[:1] == "/"]
                if paths:
                    methods = [site.method] if isinstance(site.method, str) else self.values(file, site.method, f)
                    yield from ((site.at, method, path) for method in methods if method in VERBS for path in paths)

    def helped(self, file: RustFile, span: Span):
        """The requests one helper away: each helper called in a span, with its parameters bound."""
        for m in CALL.finditer(file.code, *span):
            if m.group(1) in self.helpers and not file.code.endswith("fn ", 0, m.start()):
                found = self.find(file, m.group(1), m.start())
                if found and found[1].kind == "fn" and found[0].sites_in(found[1].value.body):
                    helper = found[1].value
                    for f in self.frames(file, m.start(), Frame()):
                        call = self.bound(file, m.end() - 1, helper, f)
                        yield from ((m.start(), method, path)
                                    for _, method, path in self.requests(found[0], helper.body, call))

    def all(self) -> dict[tuple[str, str], str]:
        """(method, path) -> the first test line that requests it."""
        out: dict[tuple[str, str], str] = {}
        for path, spans in self.spans.items():
            file = self.files[path]
            for span in spans:
                for find in (lambda s: self.requests(file, s, Frame()), lambda s: self.helped(file, s)):
                    for at, method, asked in find(span):
                        if (method, asked) not in out:
                            out[method, asked] = f"{path.relative_to(self.root)}:{file.text.count(chr(10), 0, at) + 1}"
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
        asked = path.split("?", 1)[0].split("/")
        # Two unknowns in one segment can hide a `/`: `{id}{suffix}` names no path.
        if any(not s or HOLE * 2 in s for s in asked[1:]):
            continue
        fits = [d for d in by_length[len(asked)] if all(s in ("{}", a) for s, a in zip(d, asked))]
        if fits:
            op_id = documented[min(fits, key=lambda d: [s == "{}" for s in d])].get(method)
            if op_id:
                out.setdefault(op_id, line)
    return out
