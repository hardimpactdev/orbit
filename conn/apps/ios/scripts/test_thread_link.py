"""Conn/ThreadLink.swift on its own, built with the host Swift compiler and no DesignKit.

    python3 -I -m unittest discover -s apps/ios/scripts -p 'test_*.py'   # from conn/

The parser accepts `orbit://thread/…`, the older `conn://thread/…` and `t3-thread://v2/…`, with a
task agent's `taskId`, `agentId` and `attemptId` query, and refuses malformed paths and unreadable
task identities (thread_link_check/main.swift lists the cases). Where no Swift compiler
is on PATH (the Linux bindings job) the test is skipped; the macOS job runs it.
"""

from __future__ import annotations

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
SOURCES = [HERE.parent / "Conn/ThreadLink.swift", HERE / "thread_link_check/main.swift"]


def compiler() -> list[str] | None:
    if shutil.which("xcrun"):
        return ["xcrun", "swiftc"]
    if shutil.which("swiftc"):
        return ["swiftc"]
    return None


class ThreadLinkParser(unittest.TestCase):
    def test_the_parser_reads_every_scheme_and_refuses_malformed_links(self):
        swiftc = compiler()
        if swiftc is None:
            self.skipTest("no Swift compiler on PATH")
        with tempfile.TemporaryDirectory() as folder:
            binary = Path(folder) / "thread-link-check"
            build = subprocess.run([*swiftc, "-swift-version", "6", *map(str, SOURCES), "-o", str(binary)],
                                   capture_output=True, text=True, timeout=600)
            self.assertEqual(build.returncode, 0, build.stdout + build.stderr)
            run = subprocess.run([str(binary)], capture_output=True, text=True, timeout=60)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn("thread-link-check: ok", run.stdout)


if __name__ == "__main__":
    unittest.main()
