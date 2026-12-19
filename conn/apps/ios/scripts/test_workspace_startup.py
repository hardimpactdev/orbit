"""Conn/WorkspaceStartup.swift on its own, built with the host Swift compiler and no DesignKit.

    python3 -I -m unittest discover -s apps/ios/scripts -p 'test_*.py'   # from conn/

A cold launch opens on Threads with the tab bar visible, and a saved Tasks panel route
(`panel:tasks-addon`) is never pushed full-screen again (workspace_startup_check/main.swift lists
the cases). Where no Swift compiler is on PATH (the Linux bindings job) the test is skipped.
"""

from __future__ import annotations

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
SOURCES = [HERE.parent / "Conn/WorkspaceStartup.swift", HERE / "workspace_startup_check/main.swift"]


def compiler() -> list[str] | None:
    if shutil.which("xcrun"):
        return ["xcrun", "swiftc"]
    if shutil.which("swiftc"):
        return ["swiftc"]
    return None


class WorkspaceStartup(unittest.TestCase):
    def test_cold_launch_opens_on_threads_and_never_pushes_the_tasks_panel(self):
        swiftc = compiler()
        if swiftc is None:
            self.skipTest("no Swift compiler on PATH")
        with tempfile.TemporaryDirectory() as folder:
            binary = Path(folder) / "workspace-startup-check"
            build = subprocess.run([*swiftc, "-swift-version", "6", *map(str, SOURCES), "-o", str(binary)],
                                   capture_output=True, text=True, timeout=600)
            self.assertEqual(build.returncode, 0, build.stdout + build.stderr)
            run = subprocess.run([str(binary)], capture_output=True, text=True, timeout=60)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn("workspace-startup-check: ok", run.stdout)


if __name__ == "__main__":
    unittest.main()
