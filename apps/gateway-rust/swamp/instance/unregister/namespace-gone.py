"""Check that the proof no longer owns a network or mount namespace."""
import os
from pathlib import Path
import sys

namespaces = [line.split(maxsplit=1) for line in Path(sys.argv[1]).read_text().splitlines()]
for process in Path('/proc').iterdir():
    if not process.name.isdecimal():
        continue
    for kind, expected in namespaces:
        try:
            actual = os.readlink(process / 'ns' / kind)
        except FileNotFoundError:
            continue
        if actual == expected:
            raise SystemExit(f'Process {process.name} still holds the fixture {kind} namespace')
