"""Conn/ProjectIconStyle.swift on its own, built with the host Swift compiler and no DesignKit.

    python3 -I -m unittest discover -s apps/ios/scripts -p 'test_*.py'   # from conn/

It checks the Project label order, the Lucide symbol map, the 18-color palette and the scratch
titles (project_identity_check/main.swift lists the cases), and that every Lucide name Desktop
draws with its own icon (`conn_ui::icons::project_lucide_concept`) gets a symbol other than the
folder fallback on iPhone. The monogram text and color come from conn-ffi and are tested there.
Where no Swift compiler is on PATH (the Linux bindings job) the Swift tests are skipped; the
macOS job runs them.
"""

from __future__ import annotations

from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
CONN = HERE.parents[2]
SOURCES = [HERE.parent / "Conn/ProjectIconStyle.swift", HERE / "project_identity_check/main.swift"]
DESKTOP_ICONS = CONN / "apps/gpui/crates/conn-ui/src/icons.rs"


def compiler() -> list[str] | None:
    if shutil.which("xcrun"):
        return ["xcrun", "swiftc"]
    if shutil.which("swiftc"):
        return ["swiftc"]
    return None


def desktop_lucide_names() -> list[str]:
    """The Lucide names Desktop's `project_lucide_concept` draws with an icon other than a folder."""
    text = DESKTOP_ICONS.read_text()
    body = re.search(r"fn project_lucide_concept\(.*?\{(.*?)\n\}", text, re.S)
    assert body, "project_lucide_concept not found in conn-ui icons.rs"
    names = []
    for arm, concept in re.findall(r'^\s*((?:"[^"]+"\s*\|?\s*)+)=>\s*"([^"]+)"', body.group(1), re.M):
        if not concept.startswith("superhero/folder"):
            names += re.findall(r'"([^"]+)"', arm)
    return names


class ProjectIconStyleCheck(unittest.TestCase):
    binary: Path | None = None

    @classmethod
    def setUpClass(cls):
        swiftc = compiler()
        if swiftc is None:
            return
        cls.folder = tempfile.TemporaryDirectory()
        cls.binary = Path(cls.folder.name) / "project-identity-check"
        build = subprocess.run([*swiftc, "-swift-version", "6", *map(str, SOURCES), "-o", str(cls.binary)],
                               capture_output=True, text=True, timeout=600)
        if build.returncode != 0:
            raise AssertionError(build.stdout + build.stderr)

    @classmethod
    def tearDownClass(cls):
        if cls.binary is not None:
            cls.folder.cleanup()

    def setUp(self):
        if self.binary is None:
            self.skipTest("no Swift compiler on PATH")

    def test_labels_symbols_palette_and_scratch_titles(self):
        run = subprocess.run([str(self.binary)], capture_output=True, text=True, timeout=60)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn("project-identity-check: ok", run.stdout)

    def test_every_desktop_lucide_icon_has_an_iphone_symbol(self):
        names = desktop_lucide_names()
        self.assertGreater(len(names), 10)
        run = subprocess.run([str(self.binary), "--symbols", *names], capture_output=True, text=True, timeout=60)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        mapped = dict(line.split("=", 1) for line in run.stdout.splitlines())
        self.assertEqual(sorted(mapped), sorted(names))
        self.assertEqual([n for n, symbol in mapped.items() if symbol == "folder"], [])


class DesktopLucideNames(unittest.TestCase):
    def test_the_desktop_map_parses(self):
        names = desktop_lucide_names()
        self.assertIn("rocket", names)
        self.assertNotIn("folder-code", names)


if __name__ == "__main__":
    unittest.main()
