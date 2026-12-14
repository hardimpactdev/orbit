#!/usr/bin/env python3
"""The names the Gateway API gate scripts expect, and the one file that defines each.

    python3 -I tools/ci-plan/gate_names.py check    # every name defined once, in surfaces.GATE_TEST_FILES
    python3 -I tools/ci-plan/gate_names.py files    # the files that define them, as found now

`contracts/check-gateway-api.sh` and `contracts/check-gateway-negative.sh` run tests by name (Orbit's
Gateway and Gateway core, the shared operations crate, conn-gateway-api, conn-orbit and the iPhone
app's Gateway mock) and edit source anchors in temp copies. A name that is renamed or removed makes
the script fail, but only where it runs. This check is the cheap guard: it reads the scripts' own
names, resolves each to the file that defines it, and fails when one is defined nowhere (or twice),
so a rename fails CI on the file change alone, without a Gateway build.

surfaces.GATE_TEST_FILES is committed, not derived from the tree being checked: the selector reads
it, so a change to a file that defines a name selects this check even after the name is gone from
that file. The check fails when that list and the files it finds differ, so it cannot go stale.
"""

from __future__ import annotations

import re
import shlex
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))  # -I leaves the script's folder off sys.path
import surfaces  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = ("contracts/check-gateway-api.sh", "contracts/check-gateway-negative.sh")
GATEWAY_API = "conn/apps/server/crates/conn-gateway-api"
# The crates whose tests the scripts run by name. A name resolves in exactly one of them.
CRATES = ("crates/gateway", "crates/gateway-core", "contracts/gateway-operations", "conn/crates/conn-orbit",
          GATEWAY_API)
# The files that define every name and anchor, committed in surfaces.GATE_TEST_FILES so the selector,
# which the agent copies without this file, never has to find a name that a change removed.
NAMED = surfaces.GATE_TEST_FILES

IDENT = r"[a-z_][a-z0-9_]*"
NAME = re.compile(rf"{IDENT}(?:::{IDENT})*")
ARRAY = re.compile(r"^(\w+)=\(\n(.*?)\n\)", re.M | re.S)
EDIT = re.compile(r"""edit_rs\s+"([^"]+)"\s+\$'((?:[^'\\]|\\.)*)'""")
ANSI_C = {"n": "\n", "t": "\t", "\\": "\\", "'": "'", '"': '"'}


def logical_lines(text: str) -> list[str]:
    """Lines with their backslash continuations joined."""
    return text.replace("\\\n", " ").splitlines()


def ansi_c(value: str) -> str:
    return re.sub(r"\\(.)", lambda m: ANSI_C.get(m[1], "\\" + m[1]), value)


def expected(root: Path) -> dict:
    """What the scripts expect: test names, the iPhone mock's test and the anchors their edits replace."""
    names: set[str] = set()
    mocks: list[tuple[str, str]] = []
    anchors: list[tuple[str, str]] = []
    for script in SCRIPTS:
        text = (root / script).read_text()
        # Multi-line arrays whose every item is a (qualified) Rust name: the tests a step runs by name.
        for match in ARRAY.finditer(text):
            items = [line.strip() for line in match[2].splitlines() if line.strip()]
            if items and all(NAME.fullmatch(item) for item in items):
                names.update(items)
        for line in logical_lines(text):
            words = line.strip()
            if words.startswith(("expect_ran ", "exactly_failed ")):
                try:
                    args = shlex.split(words)
                except ValueError:
                    continue
                if args[0] == "expect_ran":
                    names.update(a for a in args[2:] if NAME.fullmatch(a))
                elif len(args) > 3:
                    names.update(a for a in args[3].split() if NAME.fullmatch(a))
        for match in EDIT.finditer(text.replace("\\\n", " ")):
            target = match[1].split("/", 1)[1] if match[1].startswith("$") else match[1]
            if not target.startswith(("conn/", "contracts/", "crates/", "docs/")):
                target = f"{GATEWAY_API}/{target}"  # copy() returns the copied crate's folder
            anchors.append((target, ansi_c(match[2])))
        # The iPhone mock's comparison test: `<x>_test=<file under conn/>` and `<x>_name='<title>'`.
        for key, file in re.findall(r"^(\w+)_test=(\S+\.mjs)$", text, re.M):
            title = re.search(rf"^{key}_name='([^']*)'$", text, re.M)
            mocks.append((f"conn/{file}", title[1] if title else ""))
    return {"names": sorted(names), "mocks": mocks, "anchors": anchors}


def module_of(src: Path, file: Path) -> list[str]:
    parts = list(file.relative_to(src).with_suffix("").parts)
    if parts and parts[-1] in ("mod", "lib", "main"):
        parts.pop()
    return parts


FN = re.compile(r"\bfn\s+(\w+)\s*[(<]")
_FILES: dict[tuple[Path, str, str], list[tuple[Path, str, set[str]]]] = {}


def rust_files(root: Path, crate: str, folder: str) -> list[tuple[Path, str, set[str]]]:
    """Each `.rs` file below the crate's folder with its text and the functions it defines, read once."""
    key = (root, crate, folder)
    if key not in _FILES:
        top = root / crate / folder
        _FILES[key] = []
        for path in sorted(top.rglob("*.rs")):
            if "target" not in path.relative_to(root / crate).parts:
                text = path.read_text(errors="replace")
                _FILES[key].append((path, text, set(FN.findall(text))))
    return _FILES[key]


def resolve(root: Path, name: str) -> list[str]:
    """Every file that defines `name`: a qualified name by its module path in a crate's src/, a bare
    one (an integration test) in a crate's src/ or tests/."""
    *module, leaf = name.split("::")
    found = []
    for crate in CRATES:
        folders = ("src",) if module else ("src", "tests")
        for folder in folders:
            src = root / crate / folder
            for file, text, functions in rust_files(root, crate, folder):
                if leaf not in functions:
                    continue
                if module:
                    path = module_of(src, file)
                    inline = module[len(path):]
                    if module[:len(path)] != path or not all(
                            re.search(rf"\bmod\s+{m}\s*\{{", text) for m in inline):
                        continue
                found.append(file.relative_to(root).as_posix())
    return found


def problems_and_files(root: Path = ROOT) -> tuple[list[str], set[str]]:
    _FILES.clear()  # a test edits its tree between runs
    want = expected(root)
    problems, files = [], set()
    if not want["names"]:
        problems.append(f"no test names found in {', '.join(SCRIPTS)}: the parser no longer reads them")
    for name in want["names"]:
        found = resolve(root, name)
        if len(found) != 1:
            where = ", ".join(found) if found else "nowhere"
            problems.append(f"{name}: a gate script runs it by name; it is defined {where}"
                            f" in {', '.join(CRATES)} (exactly one file must define it)")
        files.update(found)
    for file, title in want["mocks"]:
        path = root / file
        if not path.is_file() or not title or f'test("{title}"' not in path.read_text():
            problems.append(f"{file}: a gate script runs its test {title!r}, which it does not define")
        else:
            files.add(file)
    for file, anchor in want["anchors"]:
        path = root / file
        count = path.read_text().count(anchor) if path.is_file() else 0
        if count != 1:
            problems.append(f"{file}: a gate script edits {anchor.strip()[:60]!r}, found {count} times (needs 1)")
        else:
            files.add(file)
    missing, extra = files - set(NAMED), set(NAMED) - files
    if missing or extra:
        problems.append("tools/ci-plan/surfaces.py GATE_TEST_FILES is stale: add " + (", ".join(sorted(missing)) or "-")
                        + "; remove " + (", ".join(sorted(extra)) or "-"))
    return problems, files


def main(argv: list[str]) -> int:
    command = argv[0] if argv else "check"
    if command not in ("check", "files"):
        print(__doc__.strip().splitlines()[2], file=sys.stderr)
        return 2
    try:
        problems, files = problems_and_files(ROOT)
    except (OSError, UnicodeDecodeError) as error:
        print(f"gate names: cannot read inputs: {error}", file=sys.stderr)
        return 2
    if command == "files":
        print("\n".join(sorted(files)))
        return 0
    want = expected(ROOT)
    print(f"gate names: {len(want['names'])} test names, {len(want['mocks'])} mock test, "
          f"{len(want['anchors'])} source anchors, defined in {len(files)} files")
    for problem in problems:
        print(f"FAIL {problem}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
