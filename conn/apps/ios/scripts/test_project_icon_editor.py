"""Conn/ProjectIconEditor.swift on its own, built with the host Swift compiler and no DesignKit.

    python3 -I -m unittest discover -s apps/ios/scripts -p 'test_*.py'   # from conn/

It runs project_icon_editor_check/main.swift: the Hub Project icon draft validation, the edit
session (one write at a time, the confirmed revision named, a conflict never resent, an older or
post-sign-out answer dropped, the revision never moved back) and the editor model over a fake
writer. Where no Swift compiler is on PATH (the Linux bindings job) it is skipped; the macOS job
runs it.
"""

from __future__ import annotations

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
SOURCES = [
    HERE.parent / "Conn/ProjectIconStyle.swift",
    HERE.parent / "Conn/ProjectIconEditor.swift",
    HERE / "project_icon_editor_check/main.swift",
]


def compiler() -> list[str] | None:
    if shutil.which("xcrun"):
        return ["xcrun", "swiftc"]
    if shutil.which("swiftc"):
        return ["swiftc"]
    return None


class ProjectIconEditorCheck(unittest.TestCase):
    def test_editor_cases(self):
        swiftc = compiler()
        if swiftc is None:
            self.skipTest("no Swift compiler on PATH")
        with tempfile.TemporaryDirectory() as folder:
            binary = Path(folder) / "project-icon-editor-check"
            build = subprocess.run([*swiftc, "-swift-version", "6", *map(str, SOURCES), "-o", str(binary)],
                                   capture_output=True, text=True, timeout=600)
            self.assertEqual(build.returncode, 0, build.stderr)
            run = subprocess.run([str(binary)], capture_output=True, text=True, timeout=60)
            self.assertEqual(run.returncode, 0, run.stdout + run.stderr)


if __name__ == "__main__":
    unittest.main()
