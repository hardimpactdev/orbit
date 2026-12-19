"""Conn/TaskAgentChat.swift on its own, built with the host Swift compiler and no DesignKit.

    python3 -I -m unittest discover -s apps/ios/scripts -p 'test_*.py'   # from conn/

The decisions behind a task agent opened from the Tasks panel: Hub's `Live` answer opens its own
environment and thread, history and revocation never contact a Station, the native chat offers
an approval (`awaiting_approval`), a question (`asking`) or an editable follow-up (`errored`),
and Back returns to the Tasks panel (task_agent_chat_check/main.swift lists the cases). Where
no Swift compiler is on PATH (the Linux bindings job) the test is skipped; the macOS job runs it.
"""

from __future__ import annotations

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
SOURCES = [HERE.parent / "Conn/ThreadLink.swift", HERE.parent / "Conn/TaskAgentChat.swift",
           HERE / "task_agent_chat_check/main.swift"]


def compiler() -> list[str] | None:
    if shutil.which("xcrun"):
        return ["xcrun", "swiftc"]
    if shutil.which("swiftc"):
        return ["swiftc"]
    return None


class TaskAgentChatDecisions(unittest.TestCase):
    def test_live_states_history_revocation_and_back(self):
        swiftc = compiler()
        if swiftc is None:
            self.skipTest("no Swift compiler on PATH")
        with tempfile.TemporaryDirectory() as folder:
            binary = Path(folder) / "task-agent-chat-check"
            build = subprocess.run([*swiftc, "-swift-version", "6", *map(str, SOURCES), "-o", str(binary)],
                                   capture_output=True, text=True, timeout=600)
            self.assertEqual(build.returncode, 0, build.stdout + build.stderr)
            run = subprocess.run([str(binary)], capture_output=True, text=True, timeout=60)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn("task-agent-chat-check: ok", run.stdout)

    def test_the_decisions_stay_designkit_free(self):
        text = (HERE.parent / "Conn/TaskAgentChat.swift").read_text()
        for module in ("DesignKit", "SwiftUI", "UIKit"):
            self.assertNotIn(f"import {module}", text)


if __name__ == "__main__":
    unittest.main()
