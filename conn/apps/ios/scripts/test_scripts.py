"""check_project.py and designkit_free.py on small fixture trees, and the scripts' Node tests.

    python3 -I -m unittest discover -s apps/ios/scripts -p 'test_*.py'   # from conn/
"""

import ast
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_project  # noqa: E402
import designkit_free  # noqa: E402


def write(root: Path, files: dict[str, str]):
    for name, text in files.items():
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        (root / name).write_text(text)


class CheckProject(unittest.TestCase):
    def tree(self, spec_path, pbx_path):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        repo = Path(folder.name) / "workspace"
        ios = repo / "conn/apps/ios"
        write(ios, {
            "project.yml": f'options:\n  deploymentTarget:\n    iOS: "27.0"\npackages:\n  DesignKit:\n'
                           f"    path: {spec_path}\ntargets:\n  Conn:\n    sources:\n      - path: Conn\n"
                           "    dependencies:\n      - framework: build/ConnCore.xcframework\n",
            "Conn.xcodeproj/project.pbxproj": f'relativePath = "{pbx_path}";\n',
            "Conn/App.swift": "",
        })
        return ios, repo

    def test_the_sibling_outside_the_repository_passes(self):
        path = "../../../../design-kit/DesignKit"
        self.assertEqual(check_project.problems(*self.tree(path, path)), [])

    def test_a_path_inside_the_repository_fails(self):
        path = "../../../design-kit/DesignKit"
        problems = check_project.problems(*self.tree(path, path))
        self.assertTrue(any("inside the repository" in p for p in problems), problems)

    def test_a_project_file_that_disagrees_fails(self):
        problems = check_project.problems(*self.tree("../../../../design-kit/DesignKit",
                                                     "../../../design-kit/DesignKit"))
        self.assertTrue(any("regenerate" in p for p in problems), problems)

    def test_the_real_project_passes(self):
        self.assertEqual(check_project.problems(), [])


class DesignKitFree(unittest.TestCase):
    def select(self, files):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        root = Path(folder.name)
        write(root, {"ConnCore/Generated/conn_ffi.swift": "public struct ThreadSummary {}\n", **files})
        return designkit_free.select(root)

    def test_importers_and_their_users_are_left_out(self):
        kept, why = self.select({
            "Conn/Styled.swift": "import SwiftUI\nimport DesignKit\nstruct StyledRow: View {}\n",
            "Conn/UsesStyled.swift": "struct Screen { let row: StyledRow }\n",
            "Conn/Plain.swift": "// StyledRow in a comment does not count\nlet name = \"StyledRow\"\n"
                                "struct Plain { let summary: ThreadSummary }\n",
            "Conn/Helpers.swift": "extension String {\n    var trimmedTitle: String { self }\n}\n",
            "Conn/UsesHelpers.swift": "struct T { let a = \"x\".trimmedTitle }\n",
        })
        self.assertEqual(kept, ["Conn/Helpers.swift", "Conn/Plain.swift", "Conn/UsesHelpers.swift"])
        self.assertEqual(why["Conn/Styled.swift"], "imports DesignKit")
        self.assertIn("StyledRow", why["Conn/UsesStyled.swift"])

    def test_extension_members_from_a_left_out_file_are_followed(self):
        kept, why = self.select({
            "Conn/Styled.swift": "import DesignKit\nextension View {\n    func connCard() -> some View { self }\n}\n",
            "Conn/Card.swift": "struct C { var body: some View { Text(\"\").connCard() } }\n",
        })
        self.assertEqual(kept, [])
        self.assertIn("connCard", why["Conn/Card.swift"])

    def test_the_real_app_keeps_files_and_drops_every_importer(self):
        kept, why = designkit_free.select()
        self.assertTrue(kept)
        for name in kept:
            self.assertNotIn("import DesignKit", (designkit_free.IOS / name).read_text())
        self.assertTrue(any(reason == "imports DesignKit" for reason in why.values()))


class NodeTests(unittest.TestCase):
    """Every *.test.mjs beside this file, with the node on PATH (no install, no network)."""

    def test_the_node_tests_pass(self):
        here = Path(__file__).resolve().parent
        tests = sorted(str(p) for p in here.glob("*.test.mjs"))
        self.assertTrue(tests)
        node = shutil.which("node")
        self.assertIsNotNone(node, "node is required for the iOS script tests")
        result = subprocess.run([node, "--test", *tests], cwd=here, capture_output=True, text=True,
                                timeout=300)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertRegex(result.stdout, r"(?m)^\S* ?tests [1-9]")
        self.assertRegex(result.stdout, r"(?m)^\S* ?fail 0$")


def annotations_of(tree: ast.AST):
    for node in ast.walk(tree):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            args = node.args
            for arg in [*args.posonlyargs, *args.args, *args.kwonlyargs, args.vararg, args.kwarg]:
                if arg is not None and arg.annotation is not None:
                    yield arg.annotation
            if node.returns is not None:
                yield node.returns
        elif isinstance(node, ast.AnnAssign):
            yield node.annotation


def has_future_annotations(tree: ast.Module) -> bool:
    return any(isinstance(node, ast.ImportFrom) and node.module == "__future__"
               and any(alias.name == "annotations" for alias in node.names) for node in tree.body)


class Python39(unittest.TestCase):
    """macOS runners run these scripts with Xcode's Python 3.9, so every one must parse and run there."""

    def test_every_script_parses_under_python_3_9(self):
        here = Path(__file__).resolve().parent
        scripts = sorted(here.rglob("*.py"))
        self.assertTrue(scripts)
        problems = []
        for path in scripts:
            name = path.relative_to(here)
            source = path.read_text()
            try:
                tree = ast.parse(source, str(path), feature_version=(3, 9))
            except SyntaxError as error:
                problems.append(f"{name}:{error.lineno}: not Python 3.9 syntax: {error.msg}")
                continue
            for node in ast.walk(tree):
                if type(node).__name__ == "Match":
                    problems.append(f"{name}:{node.lineno}: match statement needs Python 3.10")
            if has_future_annotations(tree):
                continue
            for annotation in annotations_of(tree):
                if any(isinstance(n, ast.BinOp) and isinstance(n.op, ast.BitOr) for n in ast.walk(annotation)):
                    problems.append(f"{name}:{annotation.lineno}: `X | Y` annotation needs "
                                    "`from __future__ import annotations` on Python 3.9")
        self.assertEqual(problems, [])

    def test_the_guard_catches_a_bare_union_annotation(self):
        tree = ast.parse("def f() -> list[str] | None:\n    return None\n")
        self.assertFalse(has_future_annotations(tree))
        self.assertTrue(any(isinstance(n, ast.BinOp) for a in annotations_of(tree) for n in ast.walk(a)))
        guarded = ast.parse("from __future__ import annotations\n\nx: int | None = None\n")
        self.assertTrue(has_future_annotations(guarded))


if __name__ == "__main__":
    unittest.main()
