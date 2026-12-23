#!/usr/bin/env python3
"""Compare the shared screen helper sources and test trees while both copies exist."""

import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools/ci-plan"))
from surfaces import CONN_SCREEN, SCREEN_HELPER  # noqa: E402


def check(root: Path) -> int:
    primary, conn = root / SCREEN_HELPER, root / CONN_SCREEN
    if not conn.exists():
        return 0

    files = {Path("Sources/ConnScreen") / f"{name}.swift"
             for name in ("Capture", "Pipeline", "Encoder", "Protocol")}
    failed = False
    for package in (primary, conn):
        tests = package / "Tests"
        if not tests.is_dir():
            print(f"Missing {tests.relative_to(root)}")
            failed = True
        files.update(p.relative_to(package) for p in tests.rglob("*") if not p.is_dir())

    for path in sorted(files):
        left, right = primary / path, conn / path
        missing = [p for p in (left, right) if not p.is_file()]
        if missing:
            for p in missing:
                print(f"Missing {p.relative_to(root)}")
            failed = True
        elif left.read_bytes() != right.read_bytes():
            print(f"Screen helper copies differ at {path}")
            failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(check(ROOT))
