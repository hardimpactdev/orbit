"""The agent reuses published Orbit binaries only through main's own release planner
(crates/agent/src/executor/instance/fleet/runtime.rs, `planner_command`). It copies plan.py and the
modules named in PLANNER_MODULES from a main commit's Git objects into a private folder and runs
`python3 -I -B` with only that folder on sys.path. These tests start the planner exactly that way, so a
new local import here that the agent would not copy fails in this repository, not on a node."""

import ast
from pathlib import Path
import json
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
RUNTIME = HERE.parents[1] / "crates/agent/src/executor/instance/fleet/runtime.rs"
# The launcher the agent runs (planner_command), with its folder as argv[1].
LAUNCH = ('import runpy, sys; p = sys.argv[1]; sys.path.insert(0, p); '
          'sys.argv = [p + "/plan.py"] + sys.argv[2:]; '
          'import json, pathlib; flag = "--releases-only"; '
          'declaration = ("RELEASES_ONLY_FLAG = " + json.dumps(flag)).encode(); '
          'supported = declaration in pathlib.Path(sys.argv[0]).read_bytes().splitlines(); '
          'sys.argv += [flag] if supported else []; '
          'runpy.run_path(sys.argv[0], run_name="__main__")')


def listed_modules():
    source = RUNTIME.read_text()
    match = re.search(r'pub\(super\) const PLANNER_MODULES: \[&str; \d+\] = \[([^\]]*)\];', source)
    assert match, "PLANNER_MODULES not found in runtime.rs"
    return re.findall(r'"([^"]+)"', match[1])


def local_imports(path):
    tree = ast.parse(path.read_text())
    names = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            names |= {alias.name.split(".")[0] for alias in node.names}
        elif isinstance(node, ast.ImportFrom) and node.module and not node.level:
            names.add(node.module.split(".")[0])
    return {name for name in names if (HERE / f"{name}.py").exists()}


class PlannerReuseTests(unittest.TestCase):
    def setUp(self):
        self.modules = listed_modules()
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.scratch = Path(directory.name)
        for name in ["plan.py", *self.modules]:
            shutil.copy(HERE / name, self.scratch / name)

    def test_the_agents_launcher_is_the_one_tested_here(self):
        source = RUNTIME.read_text()
        self.assertIn("python3 -I -B -c", source)
        flattened = re.sub(r"\\\s*\n\s*", "", source).replace('\\"', '"')
        self.assertIn(LAUNCH, flattened)
        self.assertEqual(self.modules, ["surfaces.py", "publishing.py", "publishing.json"])

    def test_every_local_import_of_the_planner_is_listed(self):
        seen, queue = set(), ["plan"]
        while queue:
            name = queue.pop()
            if name in seen:
                continue
            seen.add(name)
            queue += local_imports(HERE / f"{name}.py")
        self.assertEqual({f"{name}.py" for name in seen - {"plan"}} - set(self.modules), set(),
                         "plan.py imports a tools/ci-plan module the agent does not copy (PLANNER_MODULES)")

    def test_the_planner_starts_isolated_from_only_the_copied_modules(self):
        # The agent's own launcher, from an unrelated folder: -I adds neither the folder nor PYTHONPATH.
        run = subprocess.run([sys.executable, "-I", "-B", "-c", LAUNCH, str(self.scratch), "--help"],
                             cwd=self.scratch.parent, capture_output=True, text=True,
                             env={"PYTHONPATH": str(HERE), "PATH": "/usr/bin:/bin"})
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertIn("usage:", run.stdout)
        self.assertIn("--releases-only", run.stdout)
        check = subprocess.run([sys.executable, "-I", "-B", "-c",
                                "import sys; sys.path.insert(0, sys.argv[1]); import publishing; "
                                "print(publishing.load(publishing.FILE)['builds-main'])", str(self.scratch)],
                               capture_output=True, text=True)
        # The copy reads the same switch as the repository's own file.
        expected = str(json.loads((HERE / "publishing.json").read_text())["builds-main"])
        self.assertEqual((check.returncode, check.stdout.strip()), (0, expected), check.stderr)
        self.assertEqual(sorted(p.name for p in self.scratch.iterdir()), sorted(["plan.py", *self.modules]))

    def test_without_the_listed_modules_the_planner_fails_to_start(self):
        for name in self.modules:
            if name.endswith(".py"):
                (self.scratch / name).unlink()
        run = subprocess.run([sys.executable, "-I", "-B", "-c", LAUNCH, str(self.scratch), "--help"],
                             capture_output=True, text=True, env={"PYTHONPATH": str(HERE), "PATH": "/usr/bin:/bin"})
        self.assertNotEqual(run.returncode, 0)
        self.assertIn("ModuleNotFoundError", run.stderr)


if __name__ == "__main__":
    unittest.main()
