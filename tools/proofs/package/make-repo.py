"""Build the proof-only local APT index. Packages have one data file and no scripts."""
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile

os.umask(0o022)
repo = Path(sys.argv[1])
repo.mkdir()
entries = []
for name, versions, extra in [
    ("proof-coordinate", ("1.0-1", "2.0-1"), ""),
    ("proof-neighbor", ("1.0-1", "2.0-1"), ""),
    ("proof-consumer", ("1.0-1",), "Depends: proof-coordinate\n"),
    ("proof-side", ("1.0-1",), ""),
    ("proof-needs-side", ("1.0-1",), "Depends: proof-side\n"),
    ("proof-upgrader", ("1.0-1",), "Depends: proof-neighbor (>= 2.0-1)\n"),
    ("proof-replacer", ("1.0-1",), "Replaces: proof-neighbor\n"),
    ("proof-conflict", ("1.0-1",), "Conflicts: proof-neighbor\n"),
]:
    for version in versions:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "DEBIAN").mkdir()
            (root / "opt/package-proof").mkdir(parents=True)
            (root / "opt/package-proof" / name).write_text(version + "\n")
            control = (f"Package: {name}\nVersion: {version}\nArchitecture: all\n"
                       f"Maintainer: Fixture <fixture@invalid.test>\nDescription: inert proof data\n{extra}")
            (root / "DEBIAN/control").write_text(control)
            deb = repo / f"{name}_{version}_all.deb"
            subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", root, deb],
                           env={**os.environ, "SOURCE_DATE_EPOCH": "1700000000"}, check=True,
                           stdout=subprocess.DEVNULL)
            entries.append(control + f"Filename: ./{deb.name}\nSize: {deb.stat().st_size}\n"
                           f"SHA256: {hashlib.sha256(deb.read_bytes()).hexdigest()}\n")
(repo / "Packages").write_text("\n".join(entries))
