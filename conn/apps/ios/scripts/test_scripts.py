"""check_project.py on small fixture trees, Python 3.9 syntax checks, and the scripts' Node tests.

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


def write(root: Path, files: dict[str, str]):
    for name, text in files.items():
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        (root / name).write_text(text)


class CheckProject(unittest.TestCase):
    def tree(self, *, spec_extra="", pbx_text="// clean pbxproj\n", swift_text="import SwiftUI\n"):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        repo = Path(folder.name) / "workspace"
        ios = repo / "conn/apps/ios"
        write(ios, {
            "project.yml": 'options:\n  deploymentTarget:\n    iOS: "27.0"\n'
                           f"{spec_extra}"
                           "targets:\n  Conn:\n    sources:\n      - path: Conn\n"
                           "    dependencies:\n      - framework: build/ConnCore.xcframework\n",
            "Conn.xcodeproj/project.pbxproj": pbx_text,
            "Conn/App.swift": swift_text,
        })
        return ios, repo

    def test_self_contained_project_passes(self):
        self.assertEqual(check_project.problems(*self.tree()), [])

    def test_designkit_in_project_yml_fails(self):
        spec_extra = "packages:\n  DesignKit:\n    path: ../../../../design-kit/DesignKit\n"
        problems = check_project.problems(*self.tree(spec_extra=spec_extra))
        self.assertTrue(any("project.yml" in p and "DesignKit" in p for p in problems), problems)

    def test_designkit_in_pbxproj_fails(self):
        pbx = 'XCLocalSwiftPackageReference "../../../../design-kit/DesignKit";\n'
        problems = check_project.problems(*self.tree(pbx_text=pbx))
        self.assertTrue(any("project.pbxproj" in p for p in problems), problems)

    def test_import_designkit_in_swift_fails(self):
        problems = check_project.problems(*self.tree(swift_text="import SwiftUI\nimport DesignKit\n"))
        self.assertTrue(any("Conn/App.swift" in p and "DesignKit" in p for p in problems), problems)

    def test_the_real_project_passes(self):
        self.assertEqual(check_project.problems(), [])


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
