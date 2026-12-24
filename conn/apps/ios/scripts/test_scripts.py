"""check_project.py on small fixture trees, Python 3.9 syntax checks, and the scripts' Node tests.

    python3 -I -m unittest discover -s apps/ios/scripts -p 'test_*.py'   # from conn/
"""

import ast
import os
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

    def test_project_references_check_inline_and_nested_yaml(self):
        ios, repo = self.tree()
        (ios / "project.yml").write_text(
            'options:\n  deploymentTarget:\n    iOS: "27.0"\n'
            "targets:\n  ConnTests:\n    sources: [MissingTests]\n"
            "    dependencies:\n      - framework: Missing.xcframework\n"
        )
        self.assertCountEqual(check_project.problems(ios, repo), [
            "ConnTests: source MissingTests does not exist",
            "ConnTests: framework Missing.xcframework does not exist",
        ])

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


class BuildCore(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name).resolve()
        ios = self.root / "apps/ios"
        self.script = ios / "scripts/build-core.sh"
        self.output = ios / "build/ConnCore.xcframework"
        write(ios, {
            "project.yml": '    iOS: "27.0"\n',
            "ConnCore/Generated/conn_ffiFFI.h": "header",
            "ConnCore/Generated/conn_ffiFFI.modulemap": "module",
            "scripts/build-core.sh": Path(__file__).with_name("build-core.sh").read_text(),
        })
        write(self.root, {
            "target/aarch64-apple-ios/release/libconn_ffi.a": "device",
            "target/aarch64-apple-ios-sim/release/libconn_ffi.a": "simulator",
            "bin/rustup": """#!/bin/sh
if [ "$1" = which ]; then command -v cargo
else printf '%s\n' aarch64-apple-ios aarch64-apple-ios-sim
fi
""",
            "bin/cargo": "#!/bin/sh\nexit 0\n",
            # Rendezvous after both scripts have prepared their outputs. Xcode
            # requires a fresh destination and can leave partial files on error.
            "bin/xcodebuild": """#!/bin/sh
set -eu
while [ "$1" != -output ]; do shift; done
out=$2
echo "$out" > "$BUILD_ID.path"
if [ "$BUILD_ID" != failed ]; then
    for i in $(seq 1 500); do
        if [ -f first.path ] && [ -f second.path ]; then break; fi
        sleep 0.01
    done
    [ -f first.path ] && [ -f second.path ] || exit 1
fi
mkdir "$out" || exit 70
echo "$BUILD_ID" > "$out/device"
[ "$BUILD_ID" != failed ] || exit 70
echo "$BUILD_ID" > "$out/simulator"
""",
        })
        for tool in (self.root / "bin").iterdir():
            tool.chmod(0o755)
        if sys.platform == "linux":
            # The Linux script-test lane spells macOS lockf <fd> as flock <fd>.
            (self.root / "bin/lockf").symlink_to(shutil.which("flock"))

    def start(self, name):
        env = dict(os.environ, PATH=f"{self.root}/bin:{os.environ['PATH']}",
                   CARGO_TARGET_DIR=str(self.root / "target"), BUILD_ID=name)
        process = subprocess.Popen(["bash", self.script], cwd=self.root, env=env,
                                   stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        self.addCleanup(process.communicate)
        self.addCleanup(process.kill)
        return process

    def test_overlapping_packages_publish_one_complete_framework(self):
        processes = [self.start(name) for name in ("first", "second")]
        for process in processes:
            output, _ = process.communicate(timeout=10)
            self.assertEqual(process.returncode, 0, output)
        self.assertNotEqual((self.root / "first.path").read_text(), (self.root / "second.path").read_text())
        device = (self.output / "device").read_text()
        self.assertIn(device.strip(), ("first", "second"))
        self.assertEqual((self.output / "simulator").read_text(), device)
        self.assertEqual(sorted(p.name for p in self.output.iterdir()), ["device", "simulator"])

    def test_failed_package_preserves_previous_framework(self):
        write(self.output, {"previous": "ok"})
        process = self.start("failed")
        output, _ = process.communicate(timeout=10)
        self.assertEqual(process.returncode, 70, output)
        self.assertEqual([p.name for p in self.output.iterdir()], ["previous"])
        self.assertFalse(Path((self.root / "failed.path").read_text().strip()).exists())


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
