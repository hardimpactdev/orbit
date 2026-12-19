"""Conn/BriefSubmission.swift on its own, built with the host Swift compiler and no DesignKit.

    python3 -I -m unittest discover -s apps/ios/scripts -p 'test_*.py'   # from conn/

Save draft and Save and start from a brief proposal: what is sent (accepted fields only, a
Backlog status, `sourceLink: nil`), the in-flight lock, the locked ambiguous state after no answer
with an exact-snapshot Retry and an explicit Discard and start over, the Save then Save and start
replay with one `submissionId`, conflicts, the definitive refusals, and the source recheck before
navigation (brief_submission_check/main.swift lists the cases). ffi_stubs.swift stands in for the
UniFFI types; this test also holds it to the generated bindings. Where no Swift compiler is on
PATH (the Linux bindings job) the build is skipped; the macOS job runs it.
"""

from __future__ import annotations

from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
IOS = HERE.parent
CHECK = HERE / "brief_submission_check"
SOURCES = [IOS / "Conn/BriefSubmission.swift", CHECK / "ffi_stubs.swift", CHECK / "main.swift"]
BINDINGS = IOS / "ConnCore/Generated/conn_ffi.swift"

sys.path.insert(0, str(HERE))
import designkit_free  # noqa: E402


def compiler() -> list[str] | None:
    if shutil.which("xcrun"):
        return ["xcrun", "swiftc"]
    if shutil.which("swiftc"):
        return ["swiftc"]
    return None


def body(text: str, kind: str, name: str) -> str:
    """The text inside `kind name ... { }`, matched by braces."""
    match = re.search(rf"\b{kind}\s+{name}\b[^{{]*\{{", text)
    assert match, f"{kind} {name} not found"
    depth, index = 1, match.end()
    while depth:
        depth += {"{": 1, "}": -1}.get(text[index], 0)
        index += 1
    return text[match.end():index - 1]


def members(text: str, name: str) -> dict[str, str]:
    """A struct's stored `var name: Type` members."""
    found = {}
    for line in body(text, "struct", name).splitlines():
        m = re.match(r"\s*(?:public\s+)?var\s+(\w+)\s*:\s*([^{=]+?)\s*$", line)
        if m:
            found[m.group(1)] = m.group(2).replace(" ", "")
    return found


def cases(text: str, name: str) -> list[str]:
    """An enum's case names with their labels and types, whitespace removed."""
    stripped = re.sub(r"/\*.*?\*/|//[^\n]*", "", body(text, "enum", name), flags=re.S)
    found = []
    for m in re.finditer(r"\bcase\s+([^\n]+?(?:\([^)]*\))?)\s*(?=\bcase\b|\n\s*\n|$)", stripped, flags=re.S):
        for part in re.split(r",\s*(?![^()]*\))", m.group(1)):
            found.append(re.sub(r"\s+", "", part))
    return found


class BriefSubmissionDecisions(unittest.TestCase):
    def test_submission_state_machine(self):
        swiftc = compiler()
        if swiftc is None:
            self.skipTest("no Swift compiler on PATH")
        with tempfile.TemporaryDirectory() as folder:
            binary = Path(folder) / "brief-submission-check"
            build = subprocess.run([*swiftc, "-swift-version", "6", *map(str, SOURCES), "-o", str(binary)],
                                   capture_output=True, text=True, timeout=600)
            self.assertEqual(build.returncode, 0, build.stdout + build.stderr)
            run = subprocess.run([str(binary)], capture_output=True, text=True, timeout=60)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn("brief-submission-check: ok", run.stdout)

    def test_stubs_match_the_generated_bindings(self):
        stubs = (CHECK / "ffi_stubs.swift").read_text()
        bindings = BINDINGS.read_text()
        for name in ("FfiTaskRunner", "FfiTaskDraftSubmission", "FfiTaskReadinessIssue", "FfiTaskTodoReadiness",
                     "FfiTaskStartWaiting", "FfiTaskSummary"):
            stub, real = members(stubs, name), members(bindings, name)
            self.assertTrue(stub, name)
            for member, kind in stub.items():
                self.assertEqual(real.get(member), kind, f"{name}.{member}")
            if name != "FfiTaskSummary":
                self.assertEqual(list(stub), list(real), f"{name} members and order")
        for name in ("FfiTaskStatus", "FfiTaskSubmitError"):
            self.assertEqual(sorted(cases(stubs, name)), sorted(cases(bindings, name)), name)

    def test_the_decisions_stay_designkit_free(self):
        text = (IOS / "Conn/BriefSubmission.swift").read_text()
        for module in ("DesignKit", "SwiftUI", "UIKit"):
            self.assertNotIn(f"import {module}", text)
        kept, why = designkit_free.select(IOS)
        for path in ("Conn/BriefSubmission.swift", "Conn/BriefProposal.swift"):
            self.assertIn(path, kept, why.get(path))

    def test_submissions_never_send_a_source_link_or_raw_fields(self):
        text = (IOS / "Conn/BriefSubmission.swift").read_text()
        self.assertIn("sourceLink: nil", text)
        self.assertNotRegex(text, r"sourceLink:\s*(?!nil)\w")
        editor = (IOS / "Conn/BriefProposal.swift").read_text()
        fields = body(editor, "var", "submissionFields")
        self.assertIn("guard errors.isEmpty else { return nil }", fields)
        self.assertIn("brief: preview.briefMarkdown", fields)


if __name__ == "__main__":
    unittest.main()
