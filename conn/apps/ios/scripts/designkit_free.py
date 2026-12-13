#!/usr/bin/env python3
"""The app's Swift files that compile without the private DesignKit package.

    python3 -I apps/ios/scripts/designkit_free.py [--explain]   # prints paths relative to apps/ios

DesignKit lives outside this repository and pull request CI never sees it. CI still typechecks
every app file that does not need it, together with the generated UniFFI bindings, against the
iOS SDK. This script picks those files from the source alone, so the set follows the code.

A file is left out when it imports DesignKit, or names a type, top-level function or extension
member that only a left-out file declares (repeated until nothing changes). The result is a
conservative estimate; the macOS typecheck is what proves it. A file that needs DesignKit in a
way this script misses fails that typecheck, and is then fixed here, never skipped there.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import re
import sys

IOS = Path(__file__).resolve().parent.parent
SOURCES = ("Conn",)
BINDINGS = "ConnCore/Generated/conn_ffi.swift"

IMPORT = re.compile(r"^[ \t]*(?:@[\w()]+[ \t]+)*import[ \t]+(?:(?:struct|class|enum|protocol|typealias|func|let|var)[ \t]+)?(\w+)", re.M)
TYPE = re.compile(r"^(?:(?:@[\w.()\"]+\s+)*(?:(?:public|internal|private|fileprivate|final|open|"
                  r"nonisolated|indirect)\s+)*)(?:struct|class|enum|protocol|actor|typealias)\s+(\w+)", re.M)
TOP_FUNC = re.compile(r"^(?:(?:@[\w.()\"]+\s+)*(?:(?:public|internal|private|fileprivate|nonisolated)\s+)*)"
                      r"(?:func|let|var)\s+(\w+)", re.M)
EXTENSION = re.compile(r"^(?:(?:@[\w.()\"]+\s+)*(?:public|internal|private|fileprivate)\s+)*extension\b[^{]*\{", re.M)
MEMBER = re.compile(r"(?:func|var|let|case)\s+`?(\w+)`?")
WORD = re.compile(r"\b[A-Za-z_]\w*\b")
COMMENT = re.compile(r"//[^\n]*|/\*.*?\*/", re.S)
STRING = re.compile(r'"""(?:.|\n)*?"""|"(?:\\.|[^"\\\n])*"')


def strip(text: str) -> str:
    return STRING.sub('""', COMMENT.sub("", text))


def extension_members(text: str) -> set[str]:
    """Names declared directly inside top-level `extension ... { }` blocks."""
    names = set()
    for match in EXTENSION.finditer(text):
        depth = 1
        start = index = match.end()
        while index < len(text) and depth:
            depth += {"{": 1, "}": -1}.get(text[index], 0)
            index += 1
        body = text[start:index - 1]
        level = 0
        for line in body.splitlines():
            if level == 0:
                names.update(MEMBER.findall(line.split("{")[0]))
            level += line.count("{") - line.count("}")
    return names


def declarations(text: str) -> set[str]:
    return set(TYPE.findall(text)) | set(TOP_FUNC.findall(text)) | extension_members(text)


def select(root: Path = IOS) -> tuple[list[str], dict[str, str]]:
    files = sorted(p.relative_to(root).as_posix() for folder in SOURCES for p in (root / folder).rglob("*.swift"))
    text = {f: strip((root / f).read_text()) for f in files}
    bindings = declarations(strip((root / BINDINGS).read_text()))
    declared = {f: declarations(text[f]) for f in files}
    words = {f: set(WORD.findall(text[f])) for f in files}
    why: dict[str, str] = {}
    for f in files:
        if "DesignKit" in IMPORT.findall(text[f]):
            why[f] = "imports DesignKit"
    changed = True
    while changed:
        changed = False
        kept = [f for f in files if f not in why]
        available = bindings.union(*(declared[f] for f in kept)) if kept else set(bindings)
        missing = set().union(*(declared[f] for f in why)) - available if why else set()
        for f in kept:
            used = sorted(words[f] & missing)
            if used:
                owner = next(o for o in sorted(why) if used[0] in declared[o])
                why[f] = f"uses {used[0]} from {owner}"
                changed = True
    return [f for f in files if f not in why], why


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--explain", action="store_true", help="also print why each other file is left out")
    parser.add_argument("--root", type=Path, default=IOS, help=argparse.SUPPRESS)
    args = parser.parse_args()
    kept, why = select(args.root.resolve())
    if not kept:
        print("designkit_free: no file compiles without DesignKit; refusing an empty set", file=sys.stderr)
        return 1
    for f in kept:
        print(f)
    if args.explain:
        for f, reason in sorted(why.items()):
            print(f"left out: {f}: {reason}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
