"""monorepo/task-check.sh as Orbit's Linux launcher runs it: non-login `bash -e` with only HOME and USER,
from the Instance's application folder. Scratch repositories hold a copy of the script and a stub
check.py that records its arguments; HOME holds stub cargo, rustup and node."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "monorepo/task-check.sh"
# The stub runs a nested bare `python3`, as check.py's steps and their tools do, and records what it resolved to.
STUB = """import os, subprocess, sys
shim = os.environ["PATH"].split(os.pathsep)[0]
nested = subprocess.run(["python3", "-c", "import os, sys; print(sys.version_info >= (3, 11), os.path.realpath(sys.executable))"],
                        capture_output=True, text=True).stdout.strip()
open(__file__ + ".python", "w").write("\\n".join([nested, os.path.realpath(sys.executable), shim,
                                                  oct(os.stat(shim).st_mode & 0o777)]))
open(__file__ + ".args", "w").write(" ".join(sys.argv[1:]))
print("stub", *sys.argv[1:])
"""
GIT_ENV = {"GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1", "GIT_AUTHOR_NAME": "t",
           "GIT_AUTHOR_EMAIL": "t@example.invalid", "GIT_COMMITTER_NAME": "t",
           "GIT_COMMITTER_EMAIL": "t@example.invalid", "PATH": "/usr/bin:/bin"}


class TaskCheckTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = Path(directory.name)
        self.repo = self.tmp / "workspace"
        (self.repo / "monorepo").mkdir(parents=True)
        (self.repo / "docs").mkdir()
        shutil.copy(SCRIPT, self.repo / "monorepo/task-check.sh")
        (self.repo / "monorepo/check.py").write_text(STUB)
        self.home = self.tmp / "home"
        self.tools(["cargo", "rustup", "node"])
        self.git("init", "-q", "-b", "work")
        self.first = self.commit("docs/a.md", "a")
        self.second = self.commit("docs/b.md", "b")

    def tools(self, names):
        bin_dir = self.home / ".cargo/bin"
        if bin_dir.exists():
            shutil.rmtree(bin_dir)
        bin_dir.mkdir(parents=True)
        for name in names:
            (bin_dir / name).write_text("#!/bin/sh\nexit 0\n")
            (bin_dir / name).chmod(0o755)

    def git(self, *args):
        return subprocess.run(["git", *args], cwd=self.repo, env=GIT_ENV, check=True,
                              capture_output=True, text=True).stdout.strip()

    def commit(self, path, text):
        (self.repo / path).write_text(text)
        self.git("add", path)
        self.git("commit", "-qm", text)
        return self.git("rev-parse", "HEAD")

    def run_check(self, *args, base=None):
        # The launcher: /usr/bin/env HOME=... USER=... /bin/bash -e, in the application folder.
        env = {"HOME": str(self.home), "USER": "agent"}
        if base is not None:
            env["TASK_CHECK_BASE"] = base
        # The documented command, started from a `docs` application folder.
        run = subprocess.run(["/usr/bin/env", "-i", *[f"{k}={v}" for k, v in env.items()], "/bin/bash", "-e", "-c",
                              'cd "$1/docs" && cd "$1" && monorepo/task-check.sh "${@:2}"', "launcher",
                              str(self.repo), *args], capture_output=True, text=True)
        recorded = self.repo / "monorepo/check.py.args"
        args_seen = recorded.read_text() if recorded.exists() else None
        if recorded.exists():
            recorded.unlink()
        return run.returncode, run.stdout + run.stderr, args_seen

    def test_the_remote_main_ref_is_the_base(self):
        self.git("update-ref", "refs/remotes/origin/main", self.first)
        code, out, seen = self.run_check()
        self.assertEqual(code, 0, out)
        self.assertEqual(seen, f"run --strict --diff {self.first}..{self.second}")
        code, out, seen = self.run_check("--plan")
        self.assertEqual((code, seen), (0, f"plan --diff {self.first}..{self.second}"), out)

    def test_a_missing_remote_main_fails_even_with_a_local_branch_of_that_name(self):
        # A resumed task branch has only its own remote branch; neither it nor a local `origin/main`
        # branch stands in for main.
        self.git("branch", "origin/main", self.first)
        self.git("branch", "main", self.first)
        self.git("update-ref", "refs/remotes/origin/task-7", self.first)
        code, out, seen = self.run_check()
        self.assertEqual((code, seen), (1, None), out)
        self.assertIn("no refs/remotes/origin/main in this clone", out)

    def test_head_already_in_the_base_fails(self):
        self.git("update-ref", "refs/remotes/origin/main", self.second)
        code, out, seen = self.run_check()
        self.assertEqual((code, seen), (1, None), out)
        self.assertIn("is already in refs/remotes/origin/main", out)
        code, out, seen = self.run_check(base=self.second)
        self.assertEqual((code, seen), (1, None), out)
        self.assertIn("is already in TASK_CHECK_BASE", out)

    def test_a_pinned_base_must_be_a_full_known_commit_id(self):
        code, out, seen = self.run_check(base=self.first)
        self.assertEqual((code, seen), (0, f"run --strict --diff {self.first}..{self.second}"), out)
        for base, message in ((self.first[:12], "full 40-character commit id"), ("main", "full 40-character"),
                              ("f" * 40, "is not a commit in this clone"),
                              (self.first + "\nrm -rf /", "full 40-character")):
            with self.subTest(base=base):
                code, out, seen = self.run_check(base=base)
                self.assertEqual((code, seen), (1, None), out)
                self.assertIn(message, out)

    def test_unrelated_history_fails(self):
        self.git("checkout", "-q", "--orphan", "other")
        other = self.commit("docs/c.md", "c")
        self.git("checkout", "-q", "work")
        self.git("update-ref", "refs/remotes/origin/main", other)
        code, out, seen = self.run_check()
        self.assertEqual((code, seen), (1, None), out)
        self.assertIn("shares no history", out)

    def test_missing_platform_tools_fail_before_any_check(self):
        self.git("update-ref", "refs/remotes/origin/main", self.first)
        system = [d for d in ("/usr/local/bin", "/usr/bin", "/bin") if (Path(d) / "cargo").exists()]
        if not system:
            self.tools(["rustup", "node"])
            code, out, seen = self.run_check()
            self.assertEqual((code, seen), (1, None), out)
            self.assertIn("needs cargo", out)
        self.tools(["cargo", "rustup", "node"])
        bin_dir = self.home / ".cargo/bin"

        def old_python(name):
            (bin_dir / name).write_text("#!/bin/sh\n[ \"$1\" = --version ] && echo 'Python 3.10.12'\nexit 1\n")
            (bin_dir / name).chmod(0o755)

        # An old python3 first on PATH (a Mac's /usr/bin/python3): a newer python3.1x is selected instead, and
        # a nested bare `python3` in a step resolves to that one through a private link, removed afterwards.
        old_python("python3")
        newer = [n for n in ("python3.15", "python3.14", "python3.13", "python3.12", "python3.11")
                 if any((Path(d) / n).exists() for d in ("/usr/local/bin", "/usr/bin", "/bin", "/opt/homebrew/bin"))]
        if newer:
            code, out, seen = self.run_check()
            self.assertEqual((code, seen), (0, f"run --strict --diff {self.first}..{self.second}"), out)
            nested, selected, shim, mode = (self.repo / "monorepo/check.py.python").read_text().splitlines()
            self.assertEqual(nested, f"True {selected}")
            self.assertNotEqual(Path(selected).parent, self.home / ".cargo/bin")
            self.assertEqual(mode, "0o700")
            self.assertFalse(Path(shim).exists(), "the private python3 link outlives the run")
        # Every candidate too old: the check fails before running anything.
        for name in ("python3.15", "python3.14", "python3.13", "python3.12", "python3.11"):
            old_python(name)
        code, out, seen = self.run_check()
        self.assertEqual((code, seen), (1, None), out)
        self.assertIn("needs Python 3.11 or later", out)
        self.assertIn("3.10.12", out)

    def test_it_runs_on_bash_3_2(self):
        # A Mac's /bin/bash is 3.2: no Bash 4 expansions or builtins.
        text = SCRIPT.read_text()
        for construct in ("@Q}", "@E}", "@P}", "mapfile", "readarray", "declare -A", "local -n", ",,}", "^^}", "&>>",
                          "${!", "coproc"):
            self.assertNotIn(construct, text)
        code, out, _ = self.run_check(base="not a commit")
        self.assertEqual(code, 1)
        self.assertIn(r"not not\ a\ commit", out)

    def test_it_takes_no_other_argument(self):
        code, _, seen = self.run_check("--diff", "x..y")
        self.assertEqual((code, seen), (2, None))


if __name__ == "__main__":
    unittest.main()
