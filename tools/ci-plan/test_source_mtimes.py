"""source-mtimes.sh: a fresh checkout looks to Cargo like the tree the last release build left, by content."""
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools/ci-plan/source-mtimes.sh"
GIT = ["git", "-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"]


@unittest.skipUnless(sys.platform.startswith("linux"), "the release runner is Linux: GNU touch, find and xargs")
class SourceMtimesTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.origin, self.ws, self.cache = self.tmp / "origin", self.tmp / "workspace", self.tmp / "cache"
        self.origin.mkdir()
        self.cache.mkdir()
        self.git(self.origin, "init", "--quiet", "-b", "main")

    def git(self, cwd, *args):
        return subprocess.run([*GIT, *args], cwd=cwd, check=True, capture_output=True, text=True).stdout

    def commit(self, files, *, remove=()):
        """Commits `files` (path -> content) on the origin, as a merge to main does."""
        for path, content in files.items():
            (self.origin / path).parent.mkdir(parents=True, exist_ok=True)
            (self.origin / path).write_text(content)
        for path in remove:
            (self.origin / path).unlink()
        self.git(self.origin, "add", "--all")
        self.git(self.origin, "commit", "--quiet", "-m", "change")

    def checkout(self):
        """The release job's start: an emptied workspace and a new checkout, in the same place."""
        shutil.rmtree(self.ws, ignore_errors=True)
        self.git(self.tmp, "clone", "--quiet", str(self.origin), str(self.ws))

    def run_script(self, command, cwd=None):
        return subprocess.run(["bash", str(SCRIPT), command, str(self.cache)], cwd=cwd or self.ws,
                              capture_output=True, text=True)

    def restore(self):
        run = self.run_script("restore")
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        return run.stdout

    def build(self):
        """A release build that succeeds: a checkout, the restore and the seal. Answers each path's time."""
        self.checkout()
        self.restore()
        run = self.run_script("seal")
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        return self.times()

    def times(self):
        tracked = self.git(self.ws, "ls-tree", "-r", "-t", "-z", "--name-only", "HEAD").split("\0")[:-1]
        return {path: os.lstat(self.ws / path).st_mtime_ns for path in tracked}

    def refused(self, command, why):
        run = self.run_script(command)
        self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
        self.assertIn("::error::source-mtimes: ", run.stderr)
        self.assertIn(why, run.stderr)

    def test_unchanged_paths_keep_their_time_and_changed_ones_are_new(self):
        self.commit({"crates/a/src/lib.rs": "a1", "crates/a/migrations/1.sql": "m1", "crates/b/src/lib.rs": "b1",
                     "Cargo.toml": "w"})
        first = self.build()
        self.assertEqual(len(set(first.values())), 1, "a first build has one time for everything")
        self.assertEqual((self.cache / "source-mtimes").read_text().count("\n"), len(first))

        self.commit({"crates/b/src/lib.rs": "b2", "crates/a/migrations/2.sql": "m2"})
        self.checkout()
        fresh = self.times()
        self.assertTrue(all(fresh[path] > first[path] for path in first), "a checkout makes every path new")
        out = self.restore()
        self.assertFalse((self.cache / "source-mtimes").exists(), "no record while the build runs")
        second = self.times()
        changed = {"crates/b/src/lib.rs", "crates/a/migrations/2.sql",
                   # Each folder above a change has another tree: a build script that watches it runs again.
                   "crates", "crates/a", "crates/a/migrations", "crates/b", "crates/b/src"}
        for path, modified in second.items():
            if path in changed:
                self.assertGreater(modified, max(first.values()), path)
            else:
                self.assertEqual(modified, first[path], path)
        self.assertEqual({path for path in second if path not in first}, {"crates/a/migrations/2.sql"})
        self.assertIn(f"{len(second) - len(changed)} of {len(second)} tracked paths keep their time", out)
        self.assertIn(f"{len(changed)} are new or changed", out)
        # The time given is not ahead of the clock: what the build writes from here on is newer than every source.
        self.assertLessEqual(max(second.values()), time.time_ns())

    def test_a_reverted_file_is_new_again(self):
        """The middle build compiled the other content, so the first build's time would call its output current."""
        self.commit({"src/lib.rs": "one", "src/other.rs": "same"})
        first = self.build()
        self.commit({"src/lib.rs": "two"})
        second = self.build()
        self.commit({"src/lib.rs": "one"})
        third = self.build()
        self.assertGreater(second["src/lib.rs"], first["src/lib.rs"])
        self.assertGreater(third["src/lib.rs"], second["src/lib.rs"])
        self.assertEqual(third["src/other.rs"], first["src/other.rs"])

    def test_a_removed_file_makes_its_folder_new(self):
        self.commit({"migrations/1.sql": "1", "migrations/2.sql": "2", "src/lib.rs": "l"})
        first = self.build()
        self.commit({}, remove=["migrations/2.sql"])
        second = self.build()
        self.assertGreater(second["migrations"], first["migrations"])
        self.assertEqual(second["migrations/1.sql"], first["migrations/1.sql"])
        self.assertEqual(second["src"], first["src"])

    def test_a_mode_change_is_a_change(self):
        self.commit({"tool.sh": "#!/bin/sh\n", "src/lib.rs": "l"})
        first = self.build()
        (self.origin / "tool.sh").chmod(0o755)
        self.commit({})
        second = self.build()
        self.assertGreater(second["tool.sh"], first["tool.sh"])
        self.assertEqual(second["src/lib.rs"], first["src/lib.rs"])

    def test_a_build_that_did_not_succeed_leaves_no_record(self):
        self.commit({"src/lib.rs": "one", "src/other.rs": "same"})
        first = self.build()
        # A build that fails or is cancelled after the restore: no seal.
        self.commit({"src/lib.rs": "two"})
        self.checkout()
        self.restore()
        self.assertFalse((self.cache / "source-mtimes").exists())
        # The next build cannot know what the failed one compiled: every path is new.
        self.commit({"src/lib.rs": "one"})
        self.checkout()
        out = self.restore()
        self.assertIn("0 of 3 tracked paths keep their time", out)
        self.assertTrue(all(modified > max(first.values()) for modified in self.times().values()))
        # A record from before a clean build is gone with the cache: the same.
        self.assertEqual(self.run_script("seal").returncode, 0)
        shutil.rmtree(self.cache)
        self.cache.mkdir()
        self.checkout()
        self.assertIn("0 of 3 tracked paths keep their time", self.restore())

    def test_what_cannot_be_trusted_is_refused(self):
        self.commit({"src/lib.rs": "one"})
        self.checkout()
        self.refused("seal", "nothing to seal: restore did not run for this build")

        (self.ws / "src/lib.rs").write_text("edited")
        self.refused("restore", "the checkout differs from its commit before the build")
        self.assertFalse((self.cache / "source-mtimes.pending").exists())

        self.checkout()
        self.restore()
        (self.ws / "src/lib.rs").write_text("generated")
        self.refused("seal", "the build changed a tracked file, so its outputs are not the commit's")
        self.assertFalse((self.cache / "source-mtimes").exists())

        self.build()
        record = self.cache / "source-mtimes"
        sealed = record.read_text()
        for damaged in ("not a record\n", sealed.replace("\t", " ", 1), "99999999999" + sealed[sealed.index("\t"):]):
            record.write_text(damaged)
            self.checkout()
            self.refused("restore", "the record is damaged")
            self.assertFalse((self.cache / "source-mtimes.pending").exists())
        record.write_text(sealed)

        # An output from after this run's time: the clock went back since the last build.
        later = self.cache / "release"
        later.mkdir()
        future = os.lstat(later).st_mtime + 3600
        os.utime(later, (future, future))
        self.refused("restore", "the clock went back")
        self.assertEqual(record.read_text(), sealed, "the record stays for whoever looks into it")
        later.rmdir()

        run = subprocess.run(["bash", str(SCRIPT), "restore", str(self.tmp / "absent")], cwd=self.ws,
                             capture_output=True, text=True)
        self.assertEqual(run.returncode, 1)
        self.assertIn("the cache folder is not there", run.stderr)
        for arguments in ([], ["restore"], ["rebuild", str(self.cache)], ["seal", str(self.cache), "more"]):
            run = subprocess.run(["bash", str(SCRIPT), *arguments], cwd=self.ws, capture_output=True, text=True)
            self.assertEqual(run.returncode, 1, arguments)
            self.assertIn("usage: source-mtimes.sh restore|seal <cache folder>", run.stderr)

    def test_a_path_that_git_quotes_is_refused(self):
        self.commit({"src/lib.rs": "one", 'docs/a "quoted" name.md': "q"})
        self.checkout()
        self.refused("restore", "a tracked path needs quoting")
        # A name with spaces or bytes outside ASCII is a line like any other.
        self.commit({"docs/a plain name.md": "p", "docs/naïve.md": "n"}, remove=['docs/a "quoted" name.md'])
        first = self.build()
        self.assertEqual(self.build(), first)

    def test_no_tracked_path_of_this_repository_needs_quoting(self):
        """The release build would refuse it (above). This fails on the pull request that adds one."""
        listing = subprocess.run(["git", "-c", "core.quotePath=false", "ls-tree", "-r", "-t", "--full-tree", "HEAD"],
                                 cwd=ROOT, check=True, capture_output=True, text=True).stdout
        self.assertEqual([line for line in listing.splitlines() if '\t"' in line], [])

    @unittest.skipUnless(os.environ.get("ORBIT_TEST_CARGO_SOURCE_MTIMES") == "1" and shutil.which("cargo"),
                         "opt-in: builds a small workspace with the real Cargo (ORBIT_TEST_CARGO_SOURCE_MTIMES=1)")
    def test_cargo_rebuilds_only_what_changed_after_a_fresh_checkout(self):
        manifest = '[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n{rest}'
        self.commit({
            "Cargo.toml": '[workspace]\nmembers = ["core", "leaf", "app"]\nresolver = "2"\n',
            "core/Cargo.toml": manifest.format(name="core", rest=""),
            "core/src/lib.rs": "pub fn core() -> u8 { 1 }\n",
            # A build script that watches a folder, as the Hub's migrations are watched.
            "leaf/Cargo.toml": manifest.format(name="leaf", rest='[dependencies]\ncore = { path = "../core" }\n'),
            "leaf/build.rs": 'fn main() { println!("cargo::rerun-if-changed=data"); }\n',
            "leaf/data/one.txt": "1",
            "leaf/src/lib.rs": "pub fn leaf() -> u8 { core::core() }\n",
            "app/Cargo.toml": manifest.format(name="app", rest='[dependencies]\nleaf = { path = "../leaf" }\n'),
            "app/src/main.rs": 'fn main() { println!("{}", leaf::leaf()); }\n',
        })
        self.git(self.origin, "commit", "--quiet", "--allow-empty", "-m", "no change")
        target = self.cache / "target"

        def cargo_build(*, restore=True):
            self.checkout()
            if restore:
                self.restore()
            run = subprocess.run(["cargo", "build", "--offline"], cwd=self.ws, capture_output=True, text=True,
                                 env={**os.environ, "CARGO_TARGET_DIR": str(target), "CARGO_INCREMENTAL": "0"})
            self.assertEqual(run.returncode, 0, run.stderr)
            if restore:
                self.assertEqual(self.run_script("seal").returncode, 0)
            return sorted(line.split()[1] for line in run.stderr.splitlines() if line.lstrip().startswith("Compiling"))

        self.assertEqual(cargo_build(), ["app", "core", "leaf"])
        # Without the restore a fresh checkout of the same commit rebuilds everything: what the release job did.
        self.assertEqual(cargo_build(restore=False), ["app", "core", "leaf"])
        # With it, nothing is: the sources have the times the first build sealed, older than every output.
        self.assertEqual(cargo_build(), [])
        self.commit({"leaf/src/lib.rs": "pub fn leaf() -> u8 { core::core() + 1 }\n"})
        self.assertEqual(cargo_build(), ["app", "leaf"])
        self.commit({"leaf/data/two.txt": "2"})
        self.assertEqual(cargo_build(), ["app", "leaf"], "the watched folder changed")
        self.commit({"README.md": "docs only"})
        self.assertEqual(cargo_build(), [])
        self.commit({"core/src/lib.rs": "pub fn core() -> u8 { 2 }\n"})
        self.assertEqual(cargo_build(), ["app", "core", "leaf"])
        self.commit({"core/src/lib.rs": "pub fn core() -> u8 { 1 }\n"})
        self.assertEqual(cargo_build(), ["app", "core", "leaf"], "a revert is a change")


if __name__ == "__main__":
    unittest.main()
