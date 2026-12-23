import hashlib
import inspect
import json
import os
import shlex
import subprocess
import sys
from pathlib import Path
import tempfile
import time
import unittest
from unittest.mock import patch

import gate
import github

# The evidence #132 left: its head commit and branch, main before it, and the merge its run tested.
HEAD = "ddef4cc8d83b6cf12e9b590e8afdd46454b7052f"
BASE = "c8d75c4cbb968243f7651da029c0cff11e3a92b2"
MERGE = "4a16d9c60b3fe88376e286d2547ebaf6b90d620f"
BRANCH = "refactor/rust-agent-cli-staging"
QUOTED = "example%3Arefactor%2Frust-agent-cli-staging"
# The evidence #118 left on main: its merge commit and merged tree, main before it (the first
# parent) and that tree, and the pull request's head (the second parent) and its tree.
PR118 = {
    "number": 118,
    "merge": "1411c46aaa06f7f09f224efb309a8723d86d4ade",
    "tree": "3b0983935d0ce2d8b865a804870d4b9b6554b58c",
    "base": "eac0b50b72d9d9ad11ed421658a7bf81d9f54b18",
    "base_tree": "1e8f1a07939e4599276fcfd98e8594781d62ed4f",
    "head": "b65ec82269cb54ebac9576db6237203145a9a29d",
    "head_tree": "e16a3e3ec4efb6ec680195b4fb6cb7fa5ca8b415",
    "branch": "task-35-8692c98c471a48e9ac7d12269401c2b8",
}


class GitHubTests(unittest.TestCase):
    def setUp(self):
        # The write mechanics below run as after a reviewed opt-in (publishing.json).
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        switches = Path(directory.name) / "publishing.json"
        switches.write_text('{"builds-main": true, "builds-rehearsal": false, "static-php": false, "core-yaml-nightly": false}')
        patcher = patch.object(github.publishing, "FILE", switches)
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_publish_refuses_before_any_write_while_builds_main_is_off(self):
        sha = "a" * 40
        with tempfile.TemporaryDirectory() as directory:
            off = Path(directory) / "publishing.json"
            off.write_text('{"builds-main": false, "builds-rehearsal": false, "static-php": false, "core-yaml-nightly": false}')
            with (patch.object(github.publishing, "FILE", off),
                  patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                  patch.object(github.subprocess, "run") as run,
                  patch.object(github, "upload") as upload):
                with self.assertRaisesRegex(github.publishing.PublishingError, "builds-main is off"):
                    github.publish(Path(directory), sha, ["orbit-gateway"])
                run.assert_not_called()
                upload.assert_not_called()
    DIGEST = "0123456789abcdef"

    @staticmethod
    def trees_for(root_name, objects):
        """Git trees for a root holding `objects` ({path: object id}); nested folders get ids too."""
        trees = {root_name: {}}
        for path, oid in objects.items():
            parent = root_name
            parts = path.split("/")
            for depth, part in enumerate(parts[:-1]):
                folder = f"{root_name}:{'/'.join(parts[:depth + 1])}"
                trees[parent][part] = folder
                trees.setdefault(folder, {})
                parent = folder
            trees[parent][parts[-1]] = oid
            if path in github.TRUSTED_EXCLUDED or path in github.TRUSTED_EXCLUDED_TEST_PREFIXES:
                trees.setdefault(oid, {"check.py": f"{oid}:check.py", "README.md": f"{oid}:README.md"})
        return trees

    def fake_github(self, *, event="pull_request", head="example/orbit", path=github.WORKFLOW,
                    conclusion="success", base_ref="main", pr_head=None, landed_tree=None,
                    head_changes=None, merge_changes=None, base_missing=(), head_branch=BRANCH,
                    pulls=False, head_is_tree=False, artifact_digest=None, expired=False,
                    calls=None, attempt=None, branch_pulls=((132,),), pull=None, events=("merged",),
                    parents=None, merge_tree=None, parent_tree=None, failing=None, job_rows=None,
                    group_parents=None):
        """main at `base_tree`, and one CI run of #132 (head HEAD on BRANCH) with one tree proof artifact.

        By default the run is the evidence #132 left: its attempt records ci.yml's local calls at
        refs/pull/132/merge (MERGE), whose parents are main (BASE) and HEAD."""
        tree, base_tree = "1" * 40, "2" * 40
        # A merge group's commit is the tree it tested; a pull request's head is not.
        head_tree = tree if head_is_tree else "head-tree"
        main = {name: f"main:{name}" for name in github.TRUSTED}
        base_objects = {name: oid for name, oid in main.items() if name not in base_missing}
        trees = {**self.trees_for(base_tree, base_objects),
                 **self.trees_for(head_tree, {**main, **(head_changes or {})})}
        if not head_is_tree:
            trees.update(self.trees_for(tree, {**main, **(merge_changes or {})}))
        # A merge group's commit (HEAD when head_is_tree) is built on main (BASE), its first parent.
        commits = {HEAD: {"sha": HEAD, "tree": {"sha": head_tree},
                          "parents": [{"sha": sha} for sha in (group_parents or (BASE, "e" * 40))]},
                   BASE: {"sha": BASE, "tree": {"sha": parent_tree or base_tree}},
                   MERGE: {"sha": MERGE, "tree": {"sha": merge_tree or tree},
                           "parents": [{"sha": sha} for sha in (parents or (BASE, HEAD))]},
                   "e" * 40: {"sha": "e" * 40, "tree": {"sha": "3" * 40}},
                   "landed-sha": {"sha": "landed-sha", "tree": {"sha": landed_tree or tree}}}
        run = {"id": 42, "event": event, "path": path, "run_attempt": 2, "head_sha": HEAD,
               "head_branch": head_branch, "head_repository": {"full_name": head} if head else None,
               "pull_requests": [{"number": 132}] if pulls is True else (pulls or [])}
        if calls is None:
            calls = [{"path": f"example/orbit/.github/workflows/macos-ipc.yml@{MERGE}", "sha": MERGE,
                      "ref": "refs/pull/132/merge"}]
        recorded = {**run, "referenced_workflows": calls, **(attempt or {})}
        found = {"number": 132,
                 "base": {"ref": base_ref, "repo": {"full_name": "example/orbit"}},
                 "head": {"ref": BRANCH, "sha": pr_head or HEAD, "repo": {"full_name": "example/orbit"}},
                 "merge_commit_sha": "landed-sha"}
        if pull:
            found = {**found, **pull(found)}

        def fail_on(route):
            if failing and route.startswith(failing):
                raise subprocess.CalledProcessError(1, ["gh", "api", route], stderr="gh: Server Error (HTTP 502)")

        def api(route, *args):
            fail_on(route)
            if route == "actions/runs/42":
                return run
            if route == "actions/runs/42/attempts/2":
                return recorded
            if route == "pulls/132":
                return found
            if route.startswith("git/commits/"):
                return commits[route.removeprefix("git/commits/")]
            if route.startswith("git/trees/"):
                entries = trees[route.removeprefix("git/trees/")]
                return {"tree": [{"path": name, "sha": sha} for name, sha in entries.items()]}
            raise AssertionError(route)

        name = github.proof_name(tree, base_tree, self.DIGEST)
        uploaded = github.proof_name(tree, base_tree, artifact_digest or self.DIGEST)
        artifact = {"expired": expired, "name": uploaded, "workflow_run": {"id": 42}}
        jobs = {"jobs": job_rows if job_rows is not None else [{"name": github.CHECK, "conclusion": conclusion}]}

        def pages(route):
            fail_on(route)
            if route.startswith("actions/artifacts?"):
                self.assertIn(f"name={name}", route)
                # GitHub filters by exact name; a proof of another plan is not returned.
                return [{"artifacts": [artifact] if uploaded == name else []}]
            if route.startswith("pulls?"):
                # Every pull request, in any state, from the run's branch: the branch is encoded.
                self.assertEqual(route, f"pulls?state=all&head={QUOTED}&per_page=100")
                return [[{"number": n} for n in page] for page in branch_pulls]
            if route == "issues/132/events?per_page=100":
                return [[{"event": event} for event in events]]
            self.assertIn("/attempts/2/jobs", route)
            return [jobs]

        return tree, base_tree, api, pages

    def proved(self, **github_state):
        tree, base_tree, api, pages = self.fake_github(**github_state)
        with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
              patch.object(github, "api", side_effect=api),
              patch.object(github, "pages", side_effect=pages)):
            return github.proved(tree, base_tree, self.DIGEST)

    def test_monorepo_readme_prose_change_preserves_proof_reuse(self):
        tree, base_tree = "1" * 40, "2" * 40
        main_objects = {name: f"main:{name}" for name in github.TRUSTED}
        trees = self.trees_for(base_tree, main_objects)
        # Head/merge tree has a new `monorepo` tree sha where ONLY README.md changed.
        head_objects = {**main_objects, "monorepo": "head:monorepo"}
        trees.update(self.trees_for(tree, head_objects))
        trees["head:monorepo"] = {
            "check.py": "main:monorepo:check.py",
            "README.md": "head:monorepo:README.md",
        }
        # Changing check.py inside monorepo must still fail closed.
        bad_tree = "3" * 40
        trees.update(self.trees_for(bad_tree, {**main_objects, "monorepo": "bad:monorepo"}))
        trees["bad:monorepo"] = {
            "check.py": "bad:monorepo:check.py",
            "README.md": "main:monorepo:README.md",
        }

        def fake_api(route):
            if route.startswith("git/trees/"):
                entries = trees[route.removeprefix("git/trees/")]
                return {"tree": [{"path": name, "sha": sha} for name, sha in entries.items()]}
            raise AssertionError(route)

        with patch.object(github, "api", side_effect=fake_api):
            trusted = {path: github.trusted_value(base_tree, path) for path in github.TRUSTED}
            self.assertTrue(github.carries(tree, trusted))
            self.assertFalse(github.carries(bad_tree, trusted))

    def test_trusted_test_only_edits_preserve_proof_reuse_and_fail_closed_otherwise(self):
        tree, base_tree = "1" * 40, "2" * 40
        main_objects = {name: f"main:{name}" for name in github.TRUSTED}
        trees = self.trees_for(base_tree, main_objects)
        # Regular-file test_*.py changes under monorepo/ and tools/ci-plan/ preserve proof reuse.
        trees.update(self.trees_for(tree, {**main_objects, "monorepo": "head:monorepo", "tools/ci-plan": "head:ci-plan"}))
        # Symlink or executable test_* file fails closed.
        symlink_tree = "3" * 40
        trees.update(self.trees_for(symlink_tree, {**main_objects, "monorepo": "sym:monorepo"}))
        # Non-test file edit in tools/ci-plan fails closed.
        code_tree = "4" * 40
        trees.update(self.trees_for(code_tree, {**main_objects, "tools/ci-plan": "code:ci-plan"}))
        # Non-.py test_ file (e.g. test_helper.sh) fails closed.
        nonpy_tree = "5" * 40
        trees.update(self.trees_for(nonpy_tree, {**main_objects, "tools/ci-plan": "nonpy:ci-plan"}))
        trees["main:monorepo"] = [
            {"path": "check.py", "sha": "m-check", "mode": "100644", "type": "blob"},
            {"path": "test_check.py", "sha": "m-test-1", "mode": "100644", "type": "blob"},
        ]
        trees["main:tools/ci-plan"] = [
            {"path": "plan.py", "sha": "p-plan", "mode": "100644", "type": "blob"},
            {"path": "test_github.py", "sha": "p-test-1", "mode": "100644", "type": "blob"},
        ]
        trees["head:monorepo"] = [
            {"path": "check.py", "sha": "m-check", "mode": "100644", "type": "blob"},
            {"path": "test_check.py", "sha": "m-test-2", "mode": "100644", "type": "blob"},
            {"path": "test_new.py", "sha": "m-test-new", "mode": "100644", "type": "blob"},
        ]
        trees["head:ci-plan"] = [
            {"path": "plan.py", "sha": "p-plan", "mode": "100644", "type": "blob"},
            {"path": "test_github.py", "sha": "p-test-2", "mode": "100644", "type": "blob"},
        ]
        trees["sym:monorepo"] = [
            {"path": "check.py", "sha": "m-check", "mode": "100644", "type": "blob"},
            {"path": "test_check.py", "sha": "m-test-2", "mode": "120000", "type": "blob"},
        ]
        trees["code:ci-plan"] = [
            {"path": "plan.py", "sha": "p-plan-2", "mode": "100644", "type": "blob"},
            {"path": "test_github.py", "sha": "p-test-1", "mode": "100644", "type": "blob"},
        ]
        trees["nonpy:ci-plan"] = [
            {"path": "plan.py", "sha": "p-plan", "mode": "100644", "type": "blob"},
            {"path": "test_helper.sh", "sha": "p-sh", "mode": "100644", "type": "blob"},
        ]

        def fake_api(route):
            if route.startswith("git/trees/"):
                val = trees[route.removeprefix("git/trees/")]
                if isinstance(val, list):
                    return {"tree": val}
                return {"tree": [{"path": name, "sha": sha} for name, sha in val.items()]}
            raise AssertionError(route)

        with patch.object(github, "api", side_effect=fake_api):
            trusted = {path: github.trusted_value(base_tree, path) for path in github.TRUSTED}
            self.assertTrue(github.carries(tree, trusted))
            self.assertFalse(github.carries(symlink_tree, trusted))
            self.assertFalse(github.carries(code_tree, trusted))
            self.assertFalse(github.carries(nonpy_tree, trusted))

    def test_a_merged_pull_requests_run_proves_the_tree_from_its_recorded_merge(self):
        # #132: GitHub no longer lists the pull request on the run, the merge is recorded on the attempt.
        self.assertTrue(self.proved())
        # GitHub still listing it changes nothing.
        self.assertTrue(self.proved(pulls=True))
        # Skipped callers may or may not be recorded; every recorded one must agree.
        every = [{"path": f"example/orbit/{name}@{MERGE}", "sha": MERGE, "ref": "refs/pull/132/merge"}
                 for name in github.TRUSTED if name.startswith(".github/workflows/") and name != github.WORKFLOW]
        self.assertTrue(self.proved(calls=every))

    def test_tree_proof_binds_one_linux_build_path_even_when_the_blob_is_unchanged(self):
        old = ".github/workflows/station-linux-build.yml"
        new = ".github/workflows/conn-server-linux-build.yml"
        calls = [{"path": f"example/orbit/{new}@{MERGE}", "sha": MERGE, "ref": "refs/pull/132/merge"}]
        self.assertFalse(self.proved(calls=calls))
        self.assertFalse(self.proved(head_changes={new: f"main:{old}"}))
        original = github.object_at

        def renamed(tree, path, entries):
            if path == old:
                return None
            return original(tree, old if path == new else path, entries)

        with patch.object(github, "object_at", renamed):
            self.assertTrue(self.proved(calls=calls))
            self.assertFalse(self.proved(calls=calls, merge_changes={old: "forged"}))

    def test_a_merge_group_into_main_proves_the_tree_its_commit_tested(self):
        group = {"event": "merge_group", "head": None, "head_is_tree": True,
                 "head_branch": "gh-readonly-queue/main/pr-7-abc"}
        self.assertTrue(self.proved(**group))
        self.assertFalse(self.proved(**{**group, "head_is_tree": False}))
        self.assertFalse(self.proved(**{**group, "head_branch": "gh-readonly-queue/release/pr-7-abc"}))
        self.assertFalse(self.proved(**{**group, "head_changes": {github.WORKFLOW: "forged"}}))

    GROUP = {"event": "merge_group", "head": None, "head_is_tree": True,
             "head_branch": "gh-readonly-queue/main/pr-7-abc"}

    def test_a_merge_group_proves_only_against_its_first_parents_tree(self):
        # The queue built the group's commit on main (BASE): the base tree it tested is BASE's tree.
        self.assertTrue(self.proved(**self.GROUP))
        self.assertTrue(self.proved(**self.GROUP, group_parents=(BASE,)))
        for label, state in [
            ("first parent of another tree", {"parent_tree": "3" * 40}),
            ("another commit as the first parent", {"group_parents": ("e" * 40, BASE)}),
            ("the base only as a later parent", {"group_parents": (HEAD, BASE)}),
        ]:
            with self.subTest(label):
                state = {**self.GROUP, **state}
                self.assertFalse(self.proved(**state))
                self.assertEqual(self.lookup(**state), ["proved=false"])

    def lookup_group(self, commits=(), run=None):
        """`github.py proof` for the merge group run, with GitHub's commit answers changed per sha."""
        tree, base_tree, api, pages = self.fake_github(**self.GROUP)
        commits = dict(commits)

        def changed(route, *args):
            answer = api(route, *args)
            sha = route.removeprefix("git/commits/")
            if route.startswith("git/commits/") and sha in commits:
                return commits[sha](answer)
            if route == "actions/runs/42" and run:
                return run(answer)
            return answer

        with (patch.object(sys, "argv", ["github.py", "proof", tree, base_tree, self.DIGEST]),
              patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
              patch.object(github, "api", side_effect=changed),
              patch.object(github, "pages", side_effect=pages),
              patch("builtins.print") as printed):
            github.main()
        return [call.args[0] for call in printed.call_args_list
                if call.args and call.kwargs.get("file") is not sys.stderr]

    def test_malformed_merge_group_evidence_is_unproved(self):
        self.assertEqual(self.lookup_group(), ["proved=true"])
        drop = lambda key: lambda c: {k: v for k, v in c.items() if k != key}  # noqa: E731
        for label, state in [
            ("head sha null", {"run": lambda r: {**r, "head_sha": None}}),
            ("head sha short", {"run": lambda r: {**r, "head_sha": HEAD[:12]}}),
            ("head sha upper case", {"run": lambda r: {**r, "head_sha": HEAD.upper()}}),
            ("head branch null", {"run": lambda r: {**r, "head_branch": None}}),
            ("head branch of another queue", {"run": lambda r: {**r, "head_branch": "gh-readonly-queue/mainx/pr-7"}}),
            ("commit not an object", {"commits": {HEAD: lambda c: [c]}}),
            ("commit of another sha", {"commits": {HEAD: lambda c: {**c, "sha": "e" * 40}}}),
            ("commit without its sha", {"commits": {HEAD: drop("sha")}}),
            ("commit without a tree", {"commits": {HEAD: drop("tree")}}),
            ("commit tree null", {"commits": {HEAD: lambda c: {**c, "tree": None}}}),
            ("commit tree sha numeric", {"commits": {HEAD: lambda c: {**c, "tree": {"sha": 1}}}}),
            ("parents missing", {"commits": {HEAD: drop("parents")}}),
            ("parents null", {"commits": {HEAD: lambda c: {**c, "parents": None}}}),
            ("parents an object", {"commits": {HEAD: lambda c: {**c, "parents": {"sha": BASE}}}}),
            ("parents empty", {"commits": {HEAD: lambda c: {**c, "parents": []}}}),
            ("first parent not an object", {"commits": {HEAD: lambda c: {**c, "parents": [BASE]}}}),
            ("first parent without a sha", {"commits": {HEAD: lambda c: {**c, "parents": [{}]}}}),
            ("first parent sha short", {"commits": {HEAD: lambda c: {**c, "parents": [{"sha": BASE[:12]}]}}}),
            ("a later parent malformed", {"commits": {HEAD: lambda c: {**c, "parents": [{"sha": BASE}, None]}}}),
            ("first parent commit of another sha", {"commits": {BASE: lambda c: {**c, "sha": "e" * 40}}}),
            ("first parent commit without its sha", {"commits": {BASE: drop("sha")}}),
            ("first parent commit without a tree", {"commits": {BASE: drop("tree")}}),
            ("first parent commit not an object", {"commits": {BASE: lambda c: None}}),
        ]:
            with self.subTest(label):
                self.assertEqual(self.lookup_group(**state), ["proved=false"])

    def test_an_error_reading_merge_group_evidence_is_never_a_proof(self):
        for route in (f"git/commits/{HEAD}", f"git/commits/{BASE}"):
            with self.subTest(route):
                self.assertEqual(self.lookup(**self.GROUP, failing=route), ["proved=false"])

    def pr118_github(self, *, event="pull_request", base_tree=None, landed=None, parents=None):
        """main at #118's first parent, and one CI run of #118 that recorded its merged tree's proof.

        As a pull_request run, the attempt records ci.yml's local calls at the merge GitHub then
        landed; as a merge_group run, the queue's commit is that merge, built on main."""
        number, merge, tree, head = PR118["number"], PR118["merge"], PR118["tree"], PR118["head"]
        claimed_base = base_tree or PR118["base_tree"]
        main = {name: f"main:{name}" for name in github.TRUSTED}
        trees = {**self.trees_for(PR118["base_tree"], main), **self.trees_for(tree, main),
                 **self.trees_for(PR118["head_tree"], main)}
        commits = {
            merge: {"sha": merge, "tree": {"sha": tree},
                    "parents": [{"sha": sha} for sha in (parents or (PR118["base"], head))]},
            PR118["base"]: {"sha": PR118["base"], "tree": {"sha": PR118["base_tree"]}},
            head: {"sha": head, "tree": {"sha": PR118["head_tree"]}},
        }
        group = event == "merge_group"
        run = {"id": 42, "event": event, "path": github.WORKFLOW, "run_attempt": 1,
               "head_sha": merge if group else head,
               "head_branch": f"gh-readonly-queue/main/pr-{number}-{PR118['base']}" if group else PR118["branch"],
               "head_repository": None if group else {"full_name": "example/orbit"}, "pull_requests": []}
        recorded = {**run, "referenced_workflows": [
            {"path": f"example/orbit/.github/workflows/macos-ipc.yml@{merge}", "sha": merge,
             "ref": f"refs/pull/{number}/merge"}]}
        pull = {"number": number, "merge_commit_sha": landed or merge,
                "base": {"ref": "main", "repo": {"full_name": "example/orbit"}},
                "head": {"ref": PR118["branch"], "sha": head, "repo": {"full_name": "example/orbit"}}}

        def api(route, *args):
            if route == "actions/runs/42":
                return run
            if route == "actions/runs/42/attempts/1":
                return recorded
            if route == f"pulls/{number}":
                return pull
            if route.startswith("git/commits/"):
                return commits[route.removeprefix("git/commits/")]
            if route.startswith("git/trees/"):
                return {"tree": [{"path": name, "sha": sha}
                                 for name, sha in trees[route.removeprefix("git/trees/")].items()]}
            raise AssertionError(route)

        name = github.proof_name(tree, claimed_base, self.DIGEST)

        def pages(route):
            if route.startswith("actions/artifacts?"):
                self.assertIn(f"name={name}", route)
                return [{"artifacts": [{"expired": False, "name": name, "workflow_run": {"id": 42}}]}]
            if route.startswith("pulls?"):
                self.assertEqual(route, f"pulls?state=all&head=example%3A{PR118['branch']}&per_page=100")
                return [[{"number": number}]]
            if route == f"issues/{number}/events?per_page=100":
                return [[{"event": "merged"}, {"event": "closed"}]]
            self.assertIn("/attempts/1/jobs", route)
            return [{"jobs": [{"name": github.CHECK, "conclusion": "success"}]}]

        with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
              patch.object(github, "api", side_effect=api),
              patch.object(github, "pages", side_effect=pages)):
            return github.proved(tree, claimed_base, self.DIGEST)

    def test_pr_118_merged_tree_proves_only_against_its_first_parents_tree(self):
        # #118 merged as 1411c46a: tree 3b098393 on main at eac0b50b (tree 1e8f1a07) and head b65ec822.
        self.assertTrue(self.pr118_github())
        self.assertTrue(self.pr118_github(event="merge_group"))
        for event in ("pull_request", "merge_group"):
            with self.subTest(event, claim="the head's tree as the base"):
                # The second parent's tree is not the base #118 was tested against.
                self.assertFalse(self.pr118_github(event=event, base_tree=PR118["head_tree"]))
            with self.subTest(event, claim="the merged tree as its own base"):
                self.assertFalse(self.pr118_github(event=event, base_tree=PR118["tree"]))
            with self.subTest(event, claim="parents swapped"):
                self.assertFalse(self.pr118_github(event=event, parents=(PR118["head"], PR118["base"])))
        with self.subTest("landed as another commit"):
            self.assertFalse(self.pr118_github(landed=PR118["head"]))

    def test_a_forged_or_foreign_proof_does_not_prove_the_tree(self):
        for label, state in [
            ("fork pull request", {"head": "fork/orbit"}),
            ("no head repository", {"head": None}),
            ("push run", {"event": "push"}),
            ("another workflow", {"path": ".github/workflows/other.yml"}),
            ("failed Required checks", {"conclusion": "failure"}),
            ("cancelled Required checks", {"conclusion": "cancelled"}),
            ("skipped Required checks", {"conclusion": "skipped"}),
            ("proof of another plan (incomplete)", {"artifact_digest": "fedcba9876543210"}),
            ("expired proof", {"expired": True}),
        ]:
            with self.subTest(label):
                self.assertFalse(self.proved(**state))

    def test_the_recorded_merge_must_be_one_local_call_set_of_this_attempt(self):
        def call(**change):
            return {"path": f"example/orbit/.github/workflows/macos-ipc.yml@{MERGE}", "sha": MERGE,
                    "ref": "refs/pull/132/merge", **change}
        other = "5" * 40
        for label, state in [
            ("no recorded call (none recorded)", {"calls": []}),
            ("explicit SHA call without a ref", {"calls": [call(ref=None)]}),
            ("explicit ref call", {"calls": [call(path="example/orbit/.github/workflows/macos-ipc.yml@refs/pull/132/merge")]}),
            ("a branch ref", {"calls": [call(ref="refs/heads/main")]}),
            ("calls at two merges", {"calls": [call(), call(sha=other, path=f"example/orbit/.github/workflows/macos-ipc.yml@{other}")]}),
            ("calls for two pull requests", {"calls": [call(), call(ref="refs/pull/133/merge")]}),
            ("a call into another repository", {"calls": [call(path=f"fork/orbit/.github/workflows/macos-ipc.yml@{MERGE}")]}),
            ("a call to a workflow main does not call", {"calls": [call(path=f"example/orbit/.github/workflows/other.yml@{MERGE}")]}),
            ("the caller itself", {"calls": [call(path=f"example/orbit/{github.WORKFLOW}@{MERGE}")]}),
            ("a short SHA", {"calls": [call(sha=MERGE[:12], path=f"example/orbit/.github/workflows/macos-ipc.yml@{MERGE[:12]}")]}),
            ("another attempt", {"attempt": {"run_attempt": 1}}),
            ("an attempt of another head", {"attempt": {"head_sha": "e" * 40}}),
            ("an attempt of another workflow", {"attempt": {"path": ".github/workflows/other.yml"}}),
        ]:
            with self.subTest(label):
                self.assertFalse(self.proved(**state))

    def test_the_pull_request_is_the_only_one_ever_opened_from_the_runs_branch(self):
        for label, state in [
            ("no run branch", {"head_branch": None}),
            ("no pull request found (missing)", {"branch_pulls": ((),)}),
            ("a sibling on the same branch", {"branch_pulls": ((132, 140),)}),
            ("a closed earlier sibling on a later page", {"branch_pulls": ((132,), (97,))}),
            ("only a sibling", {"branch_pulls": ((140,),)}),
            ("GitHub lists another pull request on the run", {"pulls": [{"number": 140}]}),
            ("the pull request's head is another branch", {"pull": lambda p: {"head": {**p["head"], "ref": "other"}}}),
            ("the pull request's head is a fork", {"pull": lambda p: {"head": {**p["head"], "repo": {"full_name": "fork/orbit"}}}}),
            ("the pull request's fork is gone", {"pull": lambda p: {"head": {**p["head"], "repo": None}}}),
            ("the pull request into another repository", {"pull": lambda p: {"base": {**p["base"], "repo": {"full_name": "fork/orbit"}}}}),
            ("pull request into another branch", {"base_ref": "release"}),
            ("run of an older head", {"pr_head": "e" * 40}),
            ("landed with another tree", {"landed_tree": "3" * 40}),
            ("never merged", {"pull": lambda p: {"merge_commit_sha": None}}),
        ]:
            with self.subTest(label):
                self.assertFalse(self.proved(**state))

    def test_a_pull_request_whose_base_ever_changed_proves_nothing(self):
        for event in github.RETARGETS:
            with self.subTest(event):
                # Retargeted to main before the merge: its current base and merge commit look right.
                self.assertFalse(self.proved(events=("labeled", event, "merged")))
        self.assertTrue(self.proved(events=("head_ref_force_pushed", "head_ref_deleted", "merged")))

    def test_the_recorded_merge_is_main_and_the_head_with_the_proofs_trees(self):
        for label, state in [
            ("merge of another tree", {"merge_tree": "3" * 40}),
            ("merge into another base tree", {"parent_tree": "3" * 40}),
            ("merge of another head", {"parents": (BASE, "e" * 40)}),
            ("head as the first parent", {"parents": (HEAD, BASE)}),
            ("not a merge", {"parents": (HEAD,)}),
            ("an octopus merge", {"parents": (BASE, HEAD, "e" * 40)}),
        ]:
            with self.subTest(label):
                self.assertFalse(self.proved(**state))

    def test_a_run_that_changed_any_trusted_input_does_not_prove_the_tree(self):
        for name in github.TRUSTED:
            with self.subTest(head=name):
                self.assertFalse(self.proved(head_changes={name: "forged"}))
            with self.subTest(merge=name):
                # The merge it ran (refs/pull/N/merge) took another base's CI.
                self.assertFalse(self.proved(merge_changes={name: "forged"}))

    def test_an_error_reading_the_evidence_is_never_a_proof(self):
        for route in ("actions/artifacts?", "actions/runs/42", "actions/runs/42/attempts/2", "pulls?",
                      "pulls/132", "issues/132/events", f"git/commits/{MERGE}", f"git/commits/{BASE}",
                      "git/commits/landed-sha", "git/trees/", "actions/runs/42/attempts/2/jobs"):
            with self.subTest(route):
                tree, base_tree, api, pages = self.fake_github(failing=route)
                with (patch.object(sys, "argv", ["github.py", "proof", tree, base_tree, self.DIGEST]),
                      patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                      patch.object(github, "api", side_effect=api),
                      patch.object(github, "pages", side_effect=pages),
                      patch("builtins.print") as printed):
                    github.main()
                self.assertIn("proved=false", [call.args[0] for call in printed.call_args_list if call.args])

    def lookup(self, **github_state):
        """Run `github.py proof` as ci.yml does and return what it prints to GITHUB_OUTPUT."""
        tree, base_tree, api, pages = self.fake_github(**github_state)
        with (patch.object(sys, "argv", ["github.py", "proof", tree, base_tree, self.DIGEST]),
              patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
              patch.object(github, "api", side_effect=api),
              patch.object(github, "pages", side_effect=pages),
              patch("builtins.print") as printed):
            github.main()
        return [call.args[0] for call in printed.call_args_list
                if call.args and call.kwargs.get("file") is not sys.stderr]

    def test_a_pull_request_with_a_null_base_repository_is_unproved_not_a_crash(self):
        # GitHub answers base.repo null for a pull request whose repository record it no longer has.
        null_base = {"pull": lambda p: {"base": {**p["base"], "repo": None}}}
        self.assertFalse(self.proved(**null_base))
        self.assertEqual(self.lookup(**null_base), ["proved=false"])
        # The same evidence with the repository present still proves the tree.
        self.assertTrue(self.proved())
        self.assertEqual(self.lookup(), ["proved=true"])

    def test_missing_or_malformed_pull_request_metadata_is_unproved(self):
        for label, state in [
            ("base repository missing", {"pull": lambda p: {"base": {"ref": "main"}}}),
            ("base repository without a name", {"pull": lambda p: {"base": {**p["base"], "repo": {}}}}),
            ("base null", {"pull": lambda p: {"base": None}}),
            ("base is a string", {"pull": lambda p: {"base": "main"}}),
            ("base ref null", {"pull": lambda p: {"base": {**p["base"], "ref": None}}}),
            ("head null", {"pull": lambda p: {"head": None}}),
            ("head sha missing", {"pull": lambda p: {"head": {"ref": BRANCH, "repo": p["head"]["repo"]}}}),
            ("pull request number missing", {"pull": lambda p: {"number": None}}),
            ("pull request number as a string", {"pull": lambda p: {"number": "132"}}),
            ("merge commit not a string", {"pull": lambda p: {"merge_commit_sha": ["landed-sha"]}}),
            ("run listing without a number", {"pulls": [{}]}),
            ("run listing that is not an object", {"pulls": ["132"]}),
            ("attempt without its event", {"attempt": {"event": None}}),
            ("recorded call that is not an object", {"calls": ["refs/pull/132/merge"]}),
            ("recorded call with a numeric sha", {"calls": [{"path": "x", "sha": 1, "ref": "refs/pull/132/merge"}]}),
        ]:
            with self.subTest(label):
                self.assertFalse(self.proved(**state))
                self.assertEqual(self.lookup(**state), ["proved=false"])

    def test_malformed_run_artifact_commit_and_job_records_are_unproved(self):
        def lookup_with(artifact=None, run=None, commits=None, jobs=None, trees=None):
            tree, base_tree, api, pages = self.fake_github()

            def changed_api(route, *args):
                answer = api(route, *args)
                if route == "actions/runs/42" and run:
                    return run(answer)
                if route.startswith("git/commits/") and commits:
                    return commits(route, answer)
                if route.startswith("git/trees/") and trees:
                    return trees(answer)
                return answer

            def changed_pages(route):
                answer = pages(route)
                if route.startswith("actions/artifacts?") and artifact:
                    return artifact(answer)
                if "/jobs" in route and jobs:
                    return jobs(answer)
                return answer

            with (patch.object(sys, "argv", ["github.py", "proof", tree, base_tree, self.DIGEST]),
                  patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                  patch.object(github, "api", side_effect=changed_api),
                  patch.object(github, "pages", side_effect=changed_pages),
                  patch("builtins.print") as printed):
                github.main()
            return [call.args[0] for call in printed.call_args_list
                    if call.args and call.kwargs.get("file") is not sys.stderr]

        def each_artifact(change):
            return lambda answer: [{"artifacts": [change(dict(a)) for a in page["artifacts"]]} for page in answer]

        self.assertEqual(lookup_with(), ["proved=true"])
        for label, change in [
            ("artifact without a run", {"artifact": each_artifact(lambda a: {**a, "workflow_run": None})}),
            ("artifact run id as a string", {"artifact": each_artifact(lambda a: {**a, "workflow_run": {"id": "42"}})}),
            ("artifact expiry unknown", {"artifact": each_artifact(lambda a: {k: v for k, v in a.items() if k != "expired"})}),
            ("artifact list missing", {"artifact": lambda answer: [{}]}),
            ("artifact pages not a list", {"artifact": lambda answer: {"artifacts": []}}),
            ("run without an attempt", {"run": lambda r: {**r, "run_attempt": None}}),
            ("run attempt as a string", {"run": lambda r: {**r, "run_attempt": "2"}}),
            ("run attempt a boolean", {"run": lambda r: {**r, "run_attempt": True}}),
            ("run attempt zero", {"run": lambda r: {**r, "run_attempt": 0}}),
            ("run head sha null", {"run": lambda r: {**r, "head_sha": None}}),
            ("run event null", {"run": lambda r: {**r, "event": None}}),
            ("run head repository a string", {"run": lambda r: {**r, "head_repository": "example/orbit"}}),
            ("run not an object", {"run": lambda r: [r]}),
            ("merge parents null", {"commits": lambda route, c: {**c, "parents": None} if route.endswith(MERGE) else c}),
            ("merge parent without a sha", {"commits": lambda route, c: {**c, "parents": [{}, {"sha": HEAD}]}
                                            if route.endswith(MERGE) else c}),
            ("commit without a tree", {"commits": lambda route, c: {k: v for k, v in c.items() if k != "tree"}}),
            ("tree entries null", {"trees": lambda t: {"tree": None}}),
            ("tree entry without a sha", {"trees": lambda t: {"tree": [{"path": e["path"]} for e in t["tree"]]}}),
            ("jobs missing", {"jobs": lambda answer: [{}]}),
            ("a null job", {"jobs": lambda answer: [{"jobs": [None]}]}),
        ]:
            with self.subTest(label):
                self.assertEqual(lookup_with(**change), ["proved=false"])

    def test_a_malformed_artifact_does_not_hide_a_genuine_one(self):
        tree, base_tree, api, pages = self.fake_github()

        def with_broken_first(route):
            answer = pages(route)
            if route.startswith("actions/artifacts?"):
                broken = {"expired": False, "name": answer[0]["artifacts"][0]["name"], "workflow_run": None}
                return [{"artifacts": [broken, *answer[0]["artifacts"]]}]
            return answer

        with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
              patch.object(github, "api", side_effect=api),
              patch.object(github, "pages", side_effect=with_broken_first)):
            self.assertTrue(github.proved(tree, base_tree, self.DIGEST))

    def test_a_malformed_later_page_after_a_valid_first_page_is_unproved(self):
        # Every listing is read whole: a valid first page never stands for pages GitHub answered malformed.
        tree, base_tree, api, pages = self.fake_github()
        for label, prefix, later in [
            ("artifacts: page not an object", "actions/artifacts?", "artifacts"),
            ("artifacts: listing null", "actions/artifacts?", {"artifacts": None}),
            ("artifacts: listing an object", "actions/artifacts?", {"artifacts": {}}),
            ("artifacts: listing missing", "actions/artifacts?", {}),
            ("pull requests: page an object", "pulls?", {"number": 140}),
            ("pull requests: page null", "pulls?", None),
            ("issue events: page an object", "issues/", {"event": "base_ref_changed"}),
            ("issue events: an unnamed event", "issues/", [{"event": None}]),
            ("jobs: listing null", "actions/runs/42/attempts/2/jobs", {"jobs": None}),
            ("jobs: page not an object", "actions/runs/42/attempts/2/jobs", []),
        ]:
            for group in (False, True):
                if group and prefix in ("pulls?", "issues/"):
                    continue
                with self.subTest(label, merge_group=group):
                    state = self.GROUP if group else {}
                    tree, base_tree, api, pages = self.fake_github(**state)

                    def paged(route, pages=pages, prefix=prefix, later=later):
                        answer = pages(route)
                        return [*answer, later] if route.startswith(prefix) else answer

                    with (patch.object(sys, "argv", ["github.py", "proof", tree, base_tree, self.DIGEST]),
                          patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                          patch.object(github, "api", side_effect=api),
                          patch.object(github, "pages", side_effect=paged),
                          patch("builtins.print") as printed):
                        with self.assertRaises(github.Malformed):
                            github.proved(tree, base_tree, self.DIGEST)
                        github.main()
                    self.assertEqual([c.args[0] for c in printed.call_args_list
                                      if c.args and c.kwargs.get("file") is not sys.stderr], ["proved=false"])
        # A valid later page still leaves the genuine proof standing.
        tree, base_tree, api, pages = self.fake_github()
        with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
              patch.object(github, "api", side_effect=api),
              patch.object(github, "pages", side_effect=lambda route: [*pages(route), {"artifacts": []}]
                           if route.startswith("actions/artifacts?") else pages(route))):
            self.assertTrue(github.proved(tree, base_tree, self.DIGEST))

    def test_listings_that_are_not_lists_are_unproved(self):
        # Read as empty, a listing would hide a sibling pull request or a retarget: the lookup ends instead.
        for label, prefix in [("pull requests from the branch", "pulls?"), ("issue events", "issues/")]:
            for broken in ({"items": []}, [{"event": "base_ref_changed"}], None):
                with self.subTest(label, answer=broken):
                    tree, base_tree, api, pages = self.fake_github()
                    with (patch.object(sys, "argv", ["github.py", "proof", tree, base_tree, self.DIGEST]),
                          patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                          patch.object(github, "api", side_effect=api),
                          patch.object(github, "pages",
                                       side_effect=lambda route: broken if route.startswith(prefix) else pages(route)),
                          patch("builtins.print") as printed):
                        with self.assertRaises(github.Malformed):
                            github.proved(tree, base_tree, self.DIGEST)
                        github.main()
                    self.assertIn("proved=false", [call.args[0] for call in printed.call_args_list if call.args])
        # An event record whose name is not a string: unproved, and main() returns normally (exit 0).
        for record in ([], {}):
            with self.subTest("issue event name", event=record):
                self.assertEqual(self.lookup(events=("labeled", record, "merged")), ["proved=false"])

    def test_an_issue_event_without_a_valid_name_cannot_hide_a_base_change(self):
        # Each could be the base change GitHub recorded: the lookup ends unproved, never "not retargeted".
        for name in (None, "", 7, "BASE_REF_CHANGED", " base_ref_changed", "base_ref_changed\n"):
            with self.subTest(name=name):
                self.assertEqual(self.lookup(events=("labeled", name, "merged")), ["proved=false"])
        for record in (None, "base_ref_changed", {"actor": {}}):
            with self.subTest(record=record):
                tree, base_tree, api, pages = self.fake_github()
                with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                      patch.object(github, "api", side_effect=api),
                      patch.object(github, "pages",
                                   side_effect=lambda route: [[record]] if route.startswith("issues/") else pages(route))):
                    with self.assertRaises(github.Malformed):
                        github.proved(tree, base_tree, self.DIGEST)
        # Valid events that change no base still leave the proof standing.
        self.assertEqual(self.lookup(events=("labeled", "added_to_project_v2", "head_ref_force_pushed", "merged")),
                         ["proved=true"])

    def test_run_pull_requests_must_be_a_list_or_null(self):
        def with_listing(*value):
            tree, base_tree, api, pages = self.fake_github()

            def changed(route, *args):
                answer = api(route, *args)
                if route != "actions/runs/42":
                    return answer
                answer = {k: v for k, v in answer.items() if k != "pull_requests"}
                return {**answer, "pull_requests": value[0]} if value else answer

            with (patch.object(sys, "argv", ["github.py", "proof", tree, base_tree, self.DIGEST]),
                  patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                  patch.object(github, "api", side_effect=changed),
                  patch.object(github, "pages", side_effect=pages),
                  patch("builtins.print") as printed):
                github.main()
            return [call.args[0] for call in printed.call_args_list
                    if call.args and call.kwargs.get("file") is not sys.stderr]

        # Read as empty, these would hide another pull request GitHub linked to the run.
        for value in ({}, "", 0, False, {"number": 7}):
            with self.subTest(value=value):
                self.assertEqual(with_listing(value), ["proved=false"])
        with self.subTest("missing"):
            self.assertEqual(with_listing(), ["proved=false"])
        # GitHub answers null or an empty list when it links no pull request.
        self.assertEqual(with_listing(None), ["proved=true"])
        self.assertEqual(with_listing([]), ["proved=true"])
        self.assertEqual(with_listing([{"number": 132}]), ["proved=true"])

    def test_the_plan_step_falls_back_to_running_the_checks(self):
        """ci.yml's plan step runs `github.py proof` under `set -euo pipefail` and appends its stdout
        to GITHUB_OUTPUT; every check job runs while `proved != 'true'`. Through a real `gh` on PATH
        that answers with the recorded evidence, a null base repository prints proved=false and exits 0,
        so the plan succeeds and Required checks expects every selected job to have passed."""
        tree, base_tree, api, pages = self.fake_github()
        answers = {}
        with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
              patch.object(github, "api", side_effect=lambda route, *a: answers.setdefault(route, api(route, *a))),
              patch.object(github, "pages", side_effect=lambda route: answers.setdefault(route, pages(route)))):
            self.assertTrue(github.proved(tree, base_tree, self.DIGEST))

        def run(recorded):
            with tempfile.TemporaryDirectory() as directory:
                folder = Path(directory)
                # Replay each route verbatim without starting Python for every API call.
                routes = "".join(
                    f"  {shlex.quote(route)}) printf '%s\\n' {shlex.quote(json.dumps(answer))} ;;\n"
                    for route, answer in recorded.items()
                )
                fake = folder / "gh"
                fake.write_text(
                    '#!/bin/sh\n'
                    'case "${2#repos/example/orbit/}" in\n'
                    f'{routes}'
                    '  *) echo "gh: Not Found (HTTP 404)" >&2; exit 1 ;;\n'
                    'esac\n'
                )
                fake.chmod(0o755)
                env = {**os.environ, "GITHUB_REPOSITORY": "example/orbit", "PATH": f"{folder}:{os.environ['PATH']}"}
                # As ci.yml runs it: `python3 tools/ci-plan/github.py proof ...`.
                return subprocess.run([sys.executable, str(Path(github.__file__)), "proof", tree, base_tree,
                                       self.DIGEST], env=env, capture_output=True, text=True)

        genuine = run(answers)
        self.assertEqual((genuine.returncode, genuine.stdout), (0, "proved=true\n"), genuine.stderr)
        null_base = json.loads(json.dumps(answers))
        null_base["pulls/132"]["base"]["repo"] = None
        fallback = run(null_base)
        self.assertEqual((fallback.returncode, fallback.stdout), (0, "proved=false\n"), fallback.stderr)
        self.assertNotIn("Traceback", fallback.stderr)
        # Unproved, Required checks fails unless every selected job ran and passed.
        needs = {job: {"result": "skipped"} for job in gate.CHECK_JOBS} | {"plan": {"result": "success"}}
        self.assertTrue(gate.verdict(needs, ["rust"], proved=False, event="push", checks_only=True))
        self.assertEqual(gate.verdict(needs | {"rust": {"result": "success"}}, ["rust"], proved=False,
                                      event="push", checks_only=True), [])

    def test_a_programming_error_in_the_lookup_is_not_swallowed(self):
        tree, base_tree, api, pages = self.fake_github()
        with (patch.object(sys, "argv", ["github.py", "proof", tree, base_tree, self.DIGEST]),
              patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
              patch.object(github, "api", side_effect=TypeError("a bug")),
              patch.object(github, "pages", side_effect=pages),
              patch("builtins.print")):
            with self.assertRaises(TypeError):
                github.main()

    def test_trusted_inputs_cover_every_definition_selector_and_gate_input(self):
        for name in (".github/workflows/ci.yml", ".github/workflows/conn-gpui-checks.yml",
                     ".github/workflows/conn-server-checks.yml", ".github/workflows/conn-server-ci.yml",
                     ".github/workflows/conn-checks.yml", "tools/ci-plan", "monorepo"):
            self.assertIn(name, github.TRUSTED)
        # Commander.app ships no panels, so no panel list is a selector input any more.
        self.assertNotIn("conn/apps/gpui/panels/bundled-panels.txt", github.TRUSTED)

    def test_proofs_from_before_a_trusted_input_existed_on_main_never_count(self):
        # main before this CI had no conn-checks.yml: nothing it proved is reused afterwards.
        self.assertFalse(self.proved(base_missing=(".github/workflows/conn-checks.yml",)))

    def test_proof_names_are_versioned_and_bound_to_the_plan(self):
        name = github.proof_name("1" * 40, "2" * 40, self.DIGEST)
        self.assertEqual(name, f"ci-tree-v3-{'1' * 40}-{'2' * 40}-{self.DIGEST}")
        for digest in ("", None, "XYZ", "0123"):
            with self.subTest(digest=digest), self.assertRaises(ValueError):
                github.proof_name("1" * 40, "2" * 40, digest)

    def test_a_proof_lookup_error_reports_unproved(self):
        with (patch.object(sys, "argv", ["github.py", "proof", "1" * 40, "2" * 40, "bad"]),
              patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
              patch("builtins.print") as printed):
            github.main()
        self.assertIn("proved=false", [call.args[0] for call in printed.call_args_list if call.args])

    def test_retention_keeps_each_binary_when_only_the_other_is_built(self):
        def pair(binary, commit, created_at):
            name = f"orbit-{binary}-{commit:040x}-linux-x86_64"
            if binary == "agent":
                name += ".tar.gz"
            return [{"name": file, "created_at": created_at, "state": "uploaded"}
                    for file in (name, f"{name}.sha256")]

        for frequent, rare in [("gateway", "agent"), ("agent", "gateway")]:
            with self.subTest(frequent=frequent, rare=rare):
                oldest = pair(frequent, 0, "2026-11-01")
                # The rare binary can share the same commit with a prunable build.
                rows = oldest + pair(rare, 0, "2026-11-02")
                for i in range(1, github.KEEP_BUILDS + 2):
                    rows.extend(pair(frequent, i, f"2026-12-{i:02}"))
                partial = pair(frequent, 100, "2026-12-30")
                partial[1]["state"] = "starter"
                rows.extend(partial)

                first_single_binary = pair(frequent, 1, "2026-12-01")
                self.assertEqual(list(github.prunable_builds(rows, f"{i:040x}")),
                                 [first_single_binary, oldest])
                self.assertEqual(list(github.prunable_builds(rows, f"{0:040x}")),
                                 [first_single_binary])

    def test_publish_retry_pairs_checksum_with_the_immutable_published_binary(self):
        sha, digest = "a" * 40, "b" * 64
        package = "orbit-gateway"
        name = f"{package}-{sha}-linux-x86_64"
        old = {"state": "uploaded", "digest": f"sha256:{digest}", "name": name}
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            (directory / name).write_bytes(b"rebuilt bytes")
            checksum = directory / f"{name}.sha256"
            checksum.write_text(f"{'c' * 64}  {name}\n")
            with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                  patch.object(github, "rolling_release", return_value=1),
                  patch.object(github, "assets", side_effect=[[old], []]),
                  patch.object(github.subprocess, "run"),
                  patch.object(github, "upload") as upload):
                github.publish(directory, sha, [package])
                upload.assert_called_once_with("example/orbit", checksum, None, channel=github.MAIN)
                self.assertEqual(checksum.read_text(), f"{digest}  {name}\n")

    def test_asset_names_accept_agent_darwin_and_reject_gateway_and_dns_darwin(self):
        sha = "a" * 40
        for name, platform in [
            (f"orbit-gateway-{sha}-linux-x86_64", "linux-x86_64"),
            (f"orbit-gateway-{sha}-linux-x86_64.sha256", "linux-x86_64"),
            (f"orbit-agent-{sha}-linux-x86_64.tar.gz", "linux-x86_64"),
            (f"orbit-agent-{sha}-darwin-arm64.tar.gz", "darwin-arm64"),
            (f"orbit-agent-{sha}-darwin-arm64.tar.gz.sha256", "darwin-arm64"),
            (f"orbit-agent-{sha}-darwin-arm64.zip", "darwin-arm64"),
            (f"orbit-agent-{sha}-darwin-arm64.zip.sha256", "darwin-arm64"),
            (f"orbit-dns-{sha}-linux-x86_64", "linux-x86_64"),
            (f"orbit-dns-{sha}-linux-x86_64.sha256", "linux-x86_64"),
        ]:
            with self.subTest(name):
                self.assertEqual(github.ASSET.fullmatch(name)["platform"], platform)
        for name in [
            f"orbit-gateway-{sha}-darwin-arm64",
            f"orbit-gateway-{sha}-darwin-arm64.sha256",
            f"orbit-agent-{sha}-darwin-x86_64.tar.gz",
            f"orbit-dns-{sha}-darwin-arm64",
            f"orbit-dns-{sha}-darwin-arm64.sha256",
            f"orbit-dns-{sha}-darwin-arm64.zip",
        ]:
            with self.subTest(name):
                self.assertIsNone(github.ASSET.fullmatch(name))

    def test_retention_counts_each_platform_of_a_binary_separately(self):
        def pair(platform, commit, created_at):
            name = f"orbit-agent-{commit:040x}-{platform}.tar.gz"
            return [{"name": file, "created_at": created_at, "state": "uploaded"}
                    for file in (name, f"{name}.sha256")]

        rows = []
        # Linux and darwin agents share every commit, and each has a complete pair.
        for i in range(github.KEEP_BUILDS + 1):
            for platform in ("linux-x86_64", "darwin-arm64"):
                rows.extend(pair(platform, i, f"2026-12-{i + 1:02}"))
        pruned = list(github.prunable_builds(rows, f"{github.KEEP_BUILDS:040x}"))
        self.assertCountEqual([group[0]["name"] for group in pruned],
                              [f"orbit-agent-{0:040x}-linux-x86_64.tar.gz",
                               f"orbit-agent-{0:040x}-darwin-arm64.tar.gz"])
        # Missing darwin builds never cost the Linux agent its keep window.
        linux_only = [asset for asset in rows if "darwin" not in asset["name"]]
        self.assertEqual(len(list(github.prunable_builds(linux_only, f"{github.KEEP_BUILDS:040x}"))), 1)

    def test_stale_starter_and_prunable_builds_orphan_starter_pruning(self):
        base_ts = github.calendar.timegm((2026, 12, 16, 12, 0, 0))
        now = base_ts + github.ORPHAN_STARTER_SECONDS
        stale_ts = "2026-12-16T11:59:59Z"  # age = 3601s > 1h
        boundary_ts = "2026-12-16T12:00:00Z"  # age = 3600s == 1h (kept)
        fresh_ts = "2026-12-16T12:00:01Z"  # age = 3599s < 1h (kept)

        self.assertTrue(github.stale_starter({"state": "starter", "created_at": stale_ts}, now))
        self.assertFalse(github.stale_starter({"state": "starter", "created_at": boundary_ts}, now))
        self.assertFalse(github.stale_starter({"state": "starter", "created_at": fresh_ts}, now))
        self.assertFalse(github.stale_starter({"state": "starter", "created_at": "2026-12-16T14:00:00Z"}, now))
        for non_starter in ("uploaded", None, "", "STARTER"):
            with self.subTest(state=non_starter):
                self.assertFalse(github.stale_starter({"state": non_starter, "created_at": stale_ts}, now))
        self.assertFalse(github.stale_starter({"created_at": stale_ts}, now))
        self.assertFalse(github.stale_starter(None, now))
        for bad_created in (
            None,
            1700000000,
            ["2026-12-16T11:59:59Z"],
            "",
            "2026-12-16",
            "2026-12-16T11:59:59+00:00",
            "2026-12-16T11:59:59.000Z",
            "2026-12-16T11:59:59z",
            "2026-12-16 11:59:59Z",
            "2026-1-2T03:04:05Z",
            "2026-02-30T11:59:59Z",
            "2026-12-16T11:59:60Z",
            "2026-12-16T11:59:61Z",
            "2026-01-01T00:00:60Z",
            "2026-01-01T00:00:61Z",
            "2026-12-16T11:59:59Z\n",
            "not-a-date",
        ):
            with self.subTest(created_at=bad_created):
                self.assertFalse(github.stale_starter({"state": "starter", "created_at": bad_created}, now))
        self.assertFalse(github.stale_starter({"state": "starter"}, now))

        published = "a" * 40
        other = "b" * 40
        stale_gateway = {"id": 1, "name": f"orbit-gateway-{other}-linux-x86_64", "state": "starter", "created_at": stale_ts}
        stale_agent_sig = {"id": 2, "name": f"orbit-agent-{other}-linux-x86_64.tar.gz.sha256", "state": "starter", "created_at": stale_ts}
        stale_dns = {"id": 3, "name": f"orbit-dns-{other}-linux-x86_64", "state": "starter", "created_at": stale_ts}
        boundary_starter = {"id": 4, "name": f"orbit-gateway-{'c' * 40}-linux-x86_64", "state": "starter", "created_at": boundary_ts}
        fresh_starter = {"id": 5, "name": f"orbit-gateway-{'d' * 40}-linux-x86_64", "state": "starter", "created_at": fresh_ts}
        published_starter = {"id": 6, "name": f"orbit-gateway-{published}-linux-x86_64", "state": "starter", "created_at": stale_ts}
        missing_ts = {"id": 7, "name": f"orbit-dns-{'e' * 40}-linux-x86_64", "state": "starter"}
        date_only_ts = {"id": 8, "name": f"orbit-dns-{'f' * 40}-linux-x86_64", "state": "starter", "created_at": "2026-12-01"}
        station_starter = {"id": 9, "name": github.station_names(other)[0], "state": "starter", "created_at": stale_ts}
        lock_starter = {"id": 10, "name": github.STATION_LOCK, "state": "starter", "created_at": stale_ts}
        unrelated_starter = {"id": 11, "name": "notes.txt", "state": "starter", "created_at": stale_ts}
        darwin_gw_starter = {"id": 12, "name": f"orbit-gateway-{other}-darwin-arm64", "state": "starter", "created_at": stale_ts}

        rows = [
            stale_gateway, stale_agent_sig, stale_dns, boundary_starter, fresh_starter,
            published_starter, missing_ts, date_only_ts, station_starter, lock_starter,
            unrelated_starter, darwin_gw_starter,
        ]
        self.assertEqual(
            list(github.prunable_builds(rows, published, now=now)),
            [[stale_gateway], [stale_agent_sig], [stale_dns]],
        )
        # Default now=None uses time.time() in UTC epoch seconds.
        with patch.object(github.time, "time", return_value=now):
            self.assertEqual(
                list(github.prunable_builds(rows, published)),
                [[stale_gateway], [stale_agent_sig], [stale_dns]],
            )

    def publish_directory(self, directory, sha, names):
        for name in names:
            payload = f"bytes:{name}".encode()
            (directory / name).write_bytes(payload)
            digest = github.hashlib.sha256(payload).hexdigest()
            (directory / f"{name}.sha256").write_text(f"{digest}  {name}\n")

    def test_a_dns_only_publish_uploads_its_linux_pair_and_keeps_its_own_retention(self):
        sha = "a" * 40
        dns = f"orbit-dns-{sha}-linux-x86_64"

        def pair(name, created_at, asset_id):
            return [
                {"id": asset_id, "name": name, "created_at": created_at, "state": "uploaded"},
                {"id": asset_id + 1, "name": f"{name}.sha256", "created_at": created_at, "state": "uploaded"},
            ]

        # KEEP_BUILDS + 1 older DNS pairs, and a full window of Gateway pairs that DNS never prunes.
        historical, next_id = [], 100
        for i in range(github.KEEP_BUILDS + 1):
            historical.extend(pair(f"orbit-dns-{i:040x}-linux-x86_64", f"2026-12-{i + 1:02}", next_id))
            next_id += 2
        for i in range(github.KEEP_BUILDS):
            historical.extend(pair(f"orbit-gateway-{i:040x}-linux-x86_64", f"2026-11-{i + 1:02}", next_id))
            next_id += 2
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            self.publish_directory(directory, sha, [dns])
            with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                  patch.object(github, "rolling_release", return_value=1),
                  patch.object(github, "assets", side_effect=[[], historical]),
                  patch.object(github, "upload") as upload,
                  patch.object(github, "gh") as gh):
                github.publish(directory, sha, ["orbit-dns"])
            self.assertEqual([call.args[1].name for call in upload.call_args_list], [dns, f"{dns}.sha256"])
            self.assertEqual([call.args[3] for call in gh.call_args_list], [
                "repos/example/orbit/releases/assets/101", "repos/example/orbit/releases/assets/100"])

    def test_a_dns_publish_refuses_darwin_extra_missing_or_mismatched_assets(self):
        sha = "a" * 40
        dns = f"orbit-dns-{sha}-linux-x86_64"
        cases = [
            ("darwin dns asset", [dns, f"orbit-dns-{sha}-darwin-arm64"], None, ValueError),
            ("an agent asset nobody selected", [dns, f"orbit-agent-{sha}-linux-x86_64.tar.gz"], None, ValueError),
            ("no dns asset", [f"orbit-gateway-{sha}-linux-x86_64"], None, ValueError),
            ("a dns archive, not the binary", [f"{dns}.tar.gz"], None, ValueError),
            ("missing checksum", [dns], lambda d: (d / f"{dns}.sha256").unlink(), ValueError),
            ("mismatched checksum", [dns], lambda d: (d / f"{dns}.sha256").write_text(f"{'0' * 64}  {dns}\n"),
             subprocess.CalledProcessError),
        ]
        for label, names, mutate, exc_type in cases:
            with self.subTest(label), tempfile.TemporaryDirectory() as directory:
                directory = Path(directory)
                self.publish_directory(directory, sha, names)
                if mutate:
                    mutate(directory)
                with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                      patch.object(github, "rolling_release") as release,
                      patch.object(github, "upload") as upload):
                    with self.assertRaises(exc_type):
                        github.publish(directory, sha, ["orbit-dns"])
                    release.assert_not_called()
                    upload.assert_not_called()

    def test_publishing_the_agent_needs_linux_and_darwin_pairs(self):
        sha = "a" * 40
        linux = f"orbit-agent-{sha}-linux-x86_64.tar.gz"
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            self.publish_directory(directory, sha, [linux])
            with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                  patch.object(github, "rolling_release") as release):
                with self.assertRaises(ValueError):
                    github.publish(directory, sha, ["orbit-agent"])
                release.assert_not_called()

    def test_first_publish_uploads_only_linux_assets_and_preserves_historical_darwin(self):
        sha = "a" * 40
        gateway = f"orbit-gateway-{sha}-linux-x86_64"
        linux = f"orbit-agent-{sha}-linux-x86_64.tar.gz"
        darwin = f"orbit-agent-{sha}-darwin-arm64.zip"

        def pair(name, created_at, asset_id):
            return [
                {"id": asset_id, "name": name, "created_at": created_at, "state": "uploaded"},
                {"id": asset_id + 1, "name": f"{name}.sha256", "created_at": created_at, "state": "uploaded"},
            ]

        historical = []
        next_id = 100
        # Keep-window historical Darwin pairs plus KEEP_BUILDS + 1 Linux agent pairs.
        for i in range(github.KEEP_BUILDS):
            historical.extend(pair(f"orbit-agent-{i:040x}-darwin-arm64.tar.gz", f"2026-11-{i + 1:02}", next_id))
            next_id += 2
        for i in range(github.KEEP_BUILDS + 1):
            historical.extend(pair(f"orbit-agent-{i:040x}-linux-x86_64.tar.gz", f"2026-12-{i + 1:02}", next_id))
            next_id += 2

        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            self.publish_directory(directory, sha, [gateway, linux, darwin])
            darwin_checksum_before = (directory / f"{darwin}.sha256").read_text()
            with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                  patch.object(github, "rolling_release", return_value=1),
                  patch.object(github, "assets", side_effect=[[], historical]),
                  patch.object(github, "upload") as upload,
                  patch.object(github, "gh") as gh):
                github.publish(directory, sha, ["orbit-gateway", "orbit-agent"])
            uploaded = [call.args[1].name for call in upload.call_args_list]
            self.assertEqual(uploaded, [linux, f"{linux}.sha256", gateway, f"{gateway}.sha256"])
            self.assertEqual((directory / f"{darwin}.sha256").read_text(), darwin_checksum_before)
            # Only the excess oldest Linux agent pair (ids for i=0) is pruned; no historical Darwin asset is deleted.
            deleted_paths = [call.args[3] for call in gh.call_args_list]
            oldest_linux_pair = pair(f"orbit-agent-{0:040x}-linux-x86_64.tar.gz", "2026-12-01", 100 + 2 * github.KEEP_BUILDS)
            self.assertEqual(deleted_paths, [
                f"repos/example/orbit/releases/assets/{oldest_linux_pair[1]['id']}",
                f"repos/example/orbit/releases/assets/{oldest_linux_pair[0]['id']}",
            ])

    def test_agent_publish_retry_pairs_only_linux_checksum_and_never_uploads_darwin(self):
        sha, linux_digest, darwin_digest = "a" * 40, "b" * 64, "d" * 64
        linux = f"orbit-agent-{sha}-linux-x86_64.tar.gz"
        darwin = f"orbit-agent-{sha}-darwin-arm64.zip"
        # Retry with Linux binary already uploaded and a legacy pre-existing Darwin asset without checksum.
        existing = [
            {"id": 1, "state": "uploaded", "digest": f"sha256:{linux_digest}", "name": linux},
            {"id": 2, "state": "uploaded", "digest": f"sha256:{darwin_digest}", "name": darwin},
        ]
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            self.publish_directory(directory, sha, [linux, darwin])
            darwin_checksum_before = (directory / f"{darwin}.sha256").read_text()
            with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                  patch.object(github, "rolling_release", return_value=1),
                  patch.object(github, "assets", side_effect=[existing, existing]),
                  patch.object(github, "upload") as upload,
                  patch.object(github, "gh") as gh):
                github.publish(directory, sha, ["orbit-agent"])
            self.assertEqual((directory / f"{linux}.sha256").read_text(), f"{linux_digest}  {linux}\n")
            self.assertEqual((directory / f"{darwin}.sha256").read_text(), darwin_checksum_before)
            uploaded = [call.args[1].name for call in upload.call_args_list]
            self.assertEqual(uploaded, [f"{linux}.sha256"])
            gh.assert_not_called()

    def test_agent_publish_retry_rejects_missing_or_mismatched_published_linux_digest(self):
        sha, linux_digest = "a" * 40, "b" * 64
        linux = f"orbit-agent-{sha}-linux-x86_64.tar.gz"
        darwin = f"orbit-agent-{sha}-darwin-arm64.zip"
        cases = [
            ("missing published binary digest", [{"state": "uploaded", "digest": "", "name": linux}],
             "GitHub has no SHA-256"),
            ("mismatched published checksum digest", [
                {"state": "uploaded", "digest": f"sha256:{linux_digest}", "name": linux},
                {"state": "uploaded", "digest": f"sha256:{'0' * 64}", "name": f"{linux}.sha256"},
            ], "published checksum does not match"),
        ]
        for label, existing, pattern in cases:
            with self.subTest(label), tempfile.TemporaryDirectory() as directory:
                directory = Path(directory)
                self.publish_directory(directory, sha, [linux, darwin])
                with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                      patch.object(github, "rolling_release", return_value=1),
                      patch.object(github, "assets", return_value=existing),
                      patch.object(github, "upload") as upload):
                    with self.assertRaisesRegex(ValueError, pattern):
                        github.publish(directory, sha, ["orbit-agent"])
                    upload.assert_not_called()

    def test_publish_rejects_missing_or_malformed_checksums_before_release_lookup(self):
        sha = "a" * 40
        linux = f"orbit-agent-{sha}-linux-x86_64.tar.gz"
        darwin = f"orbit-agent-{sha}-darwin-arm64.zip"
        cases = [
            ("missing darwin checksum", lambda d: (d / f"{darwin}.sha256").unlink(), ValueError),
            ("missing linux checksum", lambda d: (d / f"{linux}.sha256").unlink(), ValueError),
            ("malformed darwin checksum", lambda d: (d / f"{darwin}.sha256").write_text("not-a-checksum\n"),
             subprocess.CalledProcessError),
            ("mismatched darwin checksum", lambda d: (d / f"{darwin}.sha256").write_text(f"{'0' * 64}  {darwin}\n"),
             subprocess.CalledProcessError),
            ("malformed linux checksum", lambda d: (d / f"{linux}.sha256").write_text("not-a-checksum\n"),
             subprocess.CalledProcessError),
            ("mismatched linux checksum", lambda d: (d / f"{linux}.sha256").write_text(f"{'0' * 64}  {linux}\n"),
             subprocess.CalledProcessError),
            ("wrong commit asset", lambda d: (d / f"orbit-agent-{'b' * 40}-linux-x86_64.tar.gz").write_bytes(b"x"),
             ValueError),
        ]
        for label, mutate, exc_type in cases:
            with self.subTest(label), tempfile.TemporaryDirectory() as directory:
                directory = Path(directory)
                self.publish_directory(directory, sha, [linux, darwin])
                mutate(directory)
                with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                      patch.object(github, "rolling_release") as release,
                      patch.object(github, "upload") as upload):
                    with self.assertRaises(exc_type):
                        github.publish(directory, sha, ["orbit-agent"])
                    release.assert_not_called()
                    upload.assert_not_called()


STATION_SHA = "5" * 40
STATION_ENV = {
    "GITHUB_REPOSITORY": "hardimpactdev/orbit", "GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/heads/main",
    "GITHUB_SHA": STATION_SHA, "GITHUB_RUN_ID": "900", "GITHUB_RUN_ATTEMPT": "1",
    "GITHUB_WORKFLOW_REF": "hardimpactdev/orbit/.github/workflows/station-linux.yml@refs/heads/main",
}


class FakeRelease:
    """builds-main as the Station publisher sees it: assets with GitHub's states and digests, the
    asset-name uniqueness the lock relies on, and every write recorded."""

    def __init__(self, rows=()):
        self.rows = [dict(row) for row in rows]
        self.next_id = 1000
        self.writes = []
        self.fail_upload = set()  # names whose upload GitHub leaves as `starter`
        self.lock_input_paths = []

    def add(self, name, data, state="uploaded", label="", created_at="2026-12-16T00:00:00Z"):
        self.next_id += 1
        digest = "sha256:" + github.hashlib.sha256(data).hexdigest()
        self.rows.append({"id": self.next_id, "name": name, "state": state, "digest": digest, "label": label,
                          "created_at": created_at, "data": data})

    def gh(self, *args, input_text=None):
        args = list(args)
        if args[:2] == ["release", "upload"]:
            path = Path(args[-1])
            self.writes.append(("upload", path.name))
            if any(row["name"] == path.name for row in self.rows):
                raise subprocess.CalledProcessError(1, "gh", stderr="already_exists (HTTP 422)")
            self.add(path.name, path.read_bytes(), "starter" if path.name in self.fail_upload else "uploaded")
            if path.name in self.fail_upload:
                raise subprocess.CalledProcessError(1, "gh", stderr="connection reset (HTTP 502)")
            return ""
        if args[:3] == ["api", "--method", "DELETE"]:
            asset_id = int(args[3].rsplit("/", 1)[1])
            row = next((row for row in self.rows if row["id"] == asset_id), None)
            if row is None:
                raise subprocess.CalledProcessError(1, "gh", stderr="Not Found (HTTP 404)")
            self.writes.append(("delete", row["name"]))
            self.rows.remove(row)
            return ""
        if args[:3] == ["api", "--method", "POST"]:
            query = dict(part.split("=", 1) for part in args[5].split("?", 1)[1].split("&"))
            name, label = query["name"], query["label"]
            if len(args) < 8 or args[6] != "--input":
                raise AssertionError(f"expected --input flag in {args}")
            input_arg = args[7]
            if input_arg == "-":
                raise subprocess.CalledProcessError(1, "gh", stderr="gh: Bad Content-Length (HTTP 400)")
            if input_text is not None:
                raise AssertionError("uploads.github.com must read from a real file, not stdin")
            payload_path = Path(input_arg)
            self.lock_input_paths.append(payload_path)
            body = payload_path.read_bytes()
            if any(row["name"] == name for row in self.rows):
                raise subprocess.CalledProcessError(1, "gh", stderr="already_exists (HTTP 422)")
            self.writes.append(("lock", label))
            self.add(name, body, label=label, created_at=self.now_text)
            return json.dumps({"id": self.next_id})
        raise AssertionError(f"unexpected gh call {args}")

    now_text = "2026-12-16T00:00:00Z"

    def assets(self, release_id):
        return [{k: v for k, v in row.items() if k != "data"} for row in self.rows]

    def names(self):
        return sorted(row["name"] for row in self.rows)

    def data(self, name):
        return next(row["data"] for row in self.rows if row["name"] == name)


class StationPublisherTests(unittest.TestCase):
    """github.py's separate Station path: staging allowlist, trusted run, immutable retries,
    repair of either missing member, the lock and retention by main history."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = Path(directory.name)
        switches = self.tmp / "publishing.json"
        switches.write_text('{"builds-main": true, "builds-rehearsal": false, "static-php": false, "core-yaml-nightly": false}')
        for patcher in (patch.object(github.publishing, "FILE", switches),
                        patch.dict(os.environ, STATION_ENV),
                        patch.object(github, "rolling_release", lambda repo, sha, channel=github.MAIN: 7),
                        patch.object(github, "upload_url", lambda release_id, name, label:
                                     f"https://uploads.github.com/repos/x/releases/7/assets?name={name}&label={label}")):
            patcher.start()
            self.addCleanup(patcher.stop)
        self.archive, self.sidecar = github.station_names(STATION_SHA)

    def stage(self, data=b"station archive bytes", sha=STATION_SHA, extra=(), sidecar=None):
        folder = Path(tempfile.mkdtemp(dir=self.tmp))
        archive, side = github.station_names(sha)
        (folder / archive).write_bytes(data)
        digest = github.hashlib.sha256(data).hexdigest()
        (folder / side).write_bytes(sidecar if sidecar is not None else f"{digest}  {archive}\n".encode())
        for name in extra:
            (folder / name).parent.mkdir(parents=True, exist_ok=True)
            (folder / name).write_bytes(b"x")
        return folder, digest

    def run_publish(self, release, folder, **options):
        with patch.object(github, "gh", release.gh), patch.object(github, "assets", release.assets), \
                patch.object(github.time, "sleep", lambda seconds: None):
            return github.station_publish(folder, STATION_SHA, **options)

    def test_names_do_not_collide_with_the_gateway_and_agent_publisher(self):
        for name in github.station_names(STATION_SHA):
            self.assertIsNone(github.ASSET.fullmatch(name))
            self.assertIsNotNone(github.STATION_ASSET.fullmatch(name))
        for name in (f"orbit-agent-{STATION_SHA}-linux-x86_64.tar.gz", f"orbit-gateway-{STATION_SHA}-linux-x86_64",
                     f"orbit-station-{STATION_SHA}-darwin-arm64.tar.gz", github.STATION_LOCK):
            self.assertIsNone(github.STATION_ASSET.fullmatch(name), name)
        # ci.yml's retention never selects a Station pair, however many there are.
        rows = [{"name": n, "state": "uploaded", "created_at": "2026", "id": i}
                for i in range(40) for n in github.station_names(f"{i:040x}")]
        self.assertEqual(list(github.prunable_builds(rows, STATION_SHA)), [])

    def test_first_publication_uploads_archive_then_exact_sidecar_under_the_lock(self):
        release = FakeRelease()
        folder, digest = self.stage()
        self.assertEqual(self.run_publish(release, folder, expected=digest), digest)
        self.assertEqual(release.names(), [self.archive, self.sidecar])
        self.assertEqual(release.data(self.sidecar), f"{digest}  {self.archive}\n".encode())
        self.assertEqual([w for w in release.writes if w[0] != "lock"],
                         [("upload", self.archive), ("upload", self.sidecar), ("delete", github.STATION_LOCK)])
        self.assertEqual(release.writes[0], ("lock", "900-1-publish"))

    def test_complete_matching_pair_is_accepted_without_a_write(self):
        release = FakeRelease()
        folder, digest = self.stage()
        self.run_publish(release, folder)
        release.writes.clear()
        again, _ = self.stage()
        self.assertEqual(self.run_publish(release, again), digest)
        self.assertEqual([w for w in release.writes if w[1] != github.STATION_LOCK and w[0] != "lock"], [])

    def test_mismatched_rebuild_fails_and_changes_nothing(self):
        for present in ("both", "archive", "sidecar"):
            with self.subTest(present):
                release = FakeRelease()
                old_digest = github.hashlib.sha256(b"first bytes").hexdigest()
                if present in ("both", "archive"):
                    release.add(self.archive, b"first bytes")
                if present in ("both", "sidecar"):
                    release.add(self.sidecar, f"{old_digest}  {self.archive}\n".encode())
                before = release.names()
                folder, _ = self.stage(b"other bytes")
                with self.assertRaisesRegex(github.StationError, "immutable"):
                    self.run_publish(release, folder)
                self.assertEqual(release.names(), before)
                self.assertEqual([w for w in release.writes if w[0] == "upload"], [])
                self.assertEqual(release.data(before[0]), b"first bytes" if before[0] == self.archive
                                 else f"{old_digest}  {self.archive}\n".encode())

    def test_repairs_either_missing_member_only_when_the_other_matches(self):
        for present in (self.archive, self.sidecar):
            with self.subTest(present):
                release = FakeRelease()
                folder, digest = self.stage()
                release.add(present, (folder / present).read_bytes())
                self.run_publish(release, folder)
                missing = self.sidecar if present == self.archive else self.archive
                self.assertEqual([w for w in release.writes if w[0] == "upload"], [("upload", missing)])
                self.assertEqual(release.names(), [self.archive, self.sidecar])

    def test_incomplete_upload_is_deleted_and_uploaded_again(self):
        release = FakeRelease()
        folder, digest = self.stage()
        release.fail_upload.add(self.sidecar)
        with self.assertRaises(subprocess.CalledProcessError):
            self.run_publish(release, folder)
        self.assertNotIn(github.STATION_LOCK, release.names())  # released on failure
        release.fail_upload.clear()
        release.writes.clear()
        self.run_publish(release, folder)
        self.assertIn(("delete", self.sidecar), release.writes)
        self.assertEqual(release.data(self.sidecar), f"{digest}  {self.archive}\n".encode())
        self.assertEqual([r["state"] for r in release.assets(7)], ["uploaded", "uploaded"])

    def test_staging_allowlist_refuses_before_any_write(self):
        other = "6" * 40
        cases = {
            "unknown name": dict(extra=("notes.txt",)),
            "nested file": dict(extra=("sub/" + self.archive,)),
            "hidden file": dict(extra=(".attempt",)),
            "another commit": dict(sha=other),
            "gateway asset": dict(extra=(f"orbit-gateway-{STATION_SHA}-linux-x86_64",)),
            "darwin platform": dict(extra=(f"orbit-station-{STATION_SHA}-darwin-arm64.tar.gz",)),
            "tampered sidecar": dict(sidecar=b"0" * 64 + f"  {self.archive}\n".encode()),
            "uppercase digest": dict(sidecar=github.hashlib.sha256(b"station archive bytes").hexdigest().upper().encode()
                                     + f"  {self.archive}\n".encode()),
            "one space": dict(sidecar=github.hashlib.sha256(b"station archive bytes").hexdigest().encode()
                              + f" {self.archive}\n".encode()),
            "no newline": dict(sidecar=github.hashlib.sha256(b"station archive bytes").hexdigest().encode()
                               + f"  {self.archive}".encode()),
            "packager name": dict(sidecar=github.hashlib.sha256(b"station archive bytes").hexdigest().encode()
                                  + b"  conn-server-0.7.5-linux-x64.tar.gz\n"),
        }
        for label, options in cases.items():
            with self.subTest(label):
                release = FakeRelease()
                folder, _ = self.stage(**options)
                with self.assertRaises(github.StationError):
                    self.run_publish(release, folder)
                self.assertEqual(release.writes, [])
        with self.subTest("missing member"):
            release = FakeRelease()
            folder, _ = self.stage()
            (folder / self.sidecar).unlink()
            with self.assertRaises(github.StationError):
                self.run_publish(release, folder)
            self.assertEqual(release.writes, [])
        with self.subTest("archive the build did not verify"):
            release = FakeRelease()
            folder, _ = self.stage()
            with self.assertRaisesRegex(github.StationError, "not the one the build verified"):
                self.run_publish(release, folder, expected="f" * 64)
            self.assertEqual(release.writes, [])

    def test_untrusted_runs_and_disabled_switch_refuse_before_any_write(self):
        cases = {
            "pull request": {"GITHUB_EVENT_NAME": "pull_request"},
            "merge group": {"GITHUB_EVENT_NAME": "merge_group"},
            "manual run": {"GITHUB_EVENT_NAME": "workflow_dispatch"},
            "fork": {"GITHUB_REPOSITORY": "someone/orbit"},
            "other branch": {"GITHUB_REF": "refs/heads/feature"},
            "tag": {"GITHUB_REF": "refs/tags/conn-server-v1.0.0"},
            "stale or other commit": {"GITHUB_SHA": "6" * 40},
            "other workflow": {"GITHUB_WORKFLOW_REF": "hardimpactdev/orbit/.github/workflows/ci.yml@refs/heads/main"},
            "workflow from a branch": {"GITHUB_WORKFLOW_REF":
                                       "hardimpactdev/orbit/.github/workflows/station-linux.yml@refs/heads/x"},
        }
        for label, change in cases.items():
            with self.subTest(label), patch.dict(os.environ, change):
                release = FakeRelease()
                folder, _ = self.stage()
                with self.assertRaises(github.StationError):
                    self.run_publish(release, folder)
                self.assertEqual(release.writes, [])
        off = self.tmp / "off.json"
        off.write_text('{"builds-main": false, "builds-rehearsal": false, "static-php": false, "core-yaml-nightly": false}')
        with patch.object(github.publishing, "FILE", off):
            release = FakeRelease()
            folder, _ = self.stage()
            with self.assertRaisesRegex(github.publishing.PublishingError, "builds-main is off"):
                self.run_publish(release, folder)
            self.assertEqual(release.writes, [])
        with self.assertRaises(github.StationError):
            github.station_files(self.tmp, "ABC")

    def test_lock_waits_for_another_run_and_frees_stale_locks(self):
        release = FakeRelease()
        release.add(github.STATION_LOCK, b"800-1-publish\n", label="800-1-publish")
        start = github.calendar.timegm((2026, 12, 16, 0, 0, 0))
        clock = [start + 10]
        sleeps = []

        def sleep(seconds):
            sleeps.append(seconds)
            clock[0] += seconds
            if len(sleeps) == 3:  # the other run releases its lock
                release.rows = [r for r in release.rows if r["name"] != github.STATION_LOCK]

        with patch.object(github, "gh", release.gh), patch.object(github, "assets", release.assets):
            github.acquire_station_lock("hardimpactdev/orbit", 7, "900-1-publish", sleep=sleep, now=lambda: clock[0])
            self.assertEqual(len(sleeps), 3)
            self.assertIn(("lock", "900-1-publish"), release.writes)
            # A lock held past every job's timeout is a dead job's: freed, not waited on.
            release = FakeRelease()
            release.add(github.STATION_LOCK, b"800-1-prune\n", label="800-1-prune")
        with patch.object(github, "gh", release.gh), patch.object(github, "assets", release.assets):
            github.acquire_station_lock("hardimpactdev/orbit", 7, "900-1-publish",
                                        sleep=lambda s: self.fail("waited on a stale lock"),
                                        now=lambda: start + github.LOCK_STALE_SECONDS + 1)
            self.assertEqual(release.writes[0], ("delete", github.STATION_LOCK))
            # A live lock past the wait refuses, and the holder's lock stays.
            release = FakeRelease()
            release.add(github.STATION_LOCK, b"800-1-prune\n", label="800-1-prune")
        with patch.object(github, "gh", release.gh), patch.object(github, "assets", release.assets):
            with self.assertRaisesRegex(github.StationError, "held the lock"):
                github.acquire_station_lock("hardimpactdev/orbit", 7, "900-1-publish", wait=0,
                                            sleep=lambda s: None, now=lambda: start + 5)
            self.assertEqual(release.writes, [])

    def test_conn_server_lock_blocks_acquisition_and_never_grants_ownership(self):
        for label, body in (("800-1-prune", b"800-1-prune\n"),
                            ("900-1-publish", b"900-1-publish\n"),
                            ("800-1-prune", b"synthetic-secret")):
            release = FakeRelease()
            release.add("conn-server-publish.lock", body, label=label)
            with self.subTest(label=label), patch.object(github, "gh", release.gh), \
                    patch.object(github, "assets", release.assets):
                with self.assertRaises(github.StationError) as error:
                    github.acquire_station_lock("example/orbit", 7, "900-1-publish", wait=0, now=lambda: 0)
                self.assertNotIn("synthetic-secret", str(error.exception))
                with self.assertRaises(github.StationError):
                    github.station_locked_assets(7, "900-1-publish")
                self.assertEqual(release.writes, [])

    def test_lock_upload_is_rechecked_before_acquisition_returns(self):
        holder = "900-1-publish"
        for race in ("missing", "stolen", "same-label", "malformed", "renamed"):
            release = FakeRelease()

            def upload(*args):
                result = release.gh(*args)
                if args[2] == "POST":
                    if race in ("missing", "stolen", "same-label"):
                        release.rows.clear()
                    if race in ("stolen", "same-label"):
                        label = holder if race == "same-label" else "800-1-prune"
                        release.add(github.STATION_LOCK, github.station_lock_payload(label), label=label)
                    elif race == "malformed":
                        release.rows[0]["digest"] = "synthetic-secret"
                    elif race == "renamed":
                        release.rows[0]["name"] = "conn-server-publish.lock"
                return result

            with self.subTest(race=race), patch.object(github, "gh", upload), \
                    patch.object(github, "assets", release.assets):
                with self.assertRaises(github.StationError) as error:
                    github.acquire_station_lock("example/orbit", 7, holder)
                self.assertNotIn("synthetic-secret", str(error.exception))
                self.assertEqual([row["id"] for row in release.rows],
                                 [release.next_id] if race in ("stolen", "same-label") else [])
                expected = [("lock", holder)]
                if race in ("malformed", "renamed"):
                    name = "conn-server-publish.lock" if race == "renamed" else github.STATION_LOCK
                    expected.append(("delete", name))
                self.assertEqual(release.writes, expected)

    def test_failed_or_incomplete_listing_after_upload_releases_the_created_id(self):
        for failure in ("502", "not yet listed"):
            release = FakeRelease()
            reads = []

            def listing(release_id):
                reads.append(release_id)
                if len(reads) == 2 and failure == "502":
                    raise subprocess.CalledProcessError(1, "gh", stderr="HTTP 502")
                return []

            with self.subTest(failure=failure), patch.object(github, "gh", release.gh), \
                    patch.object(github, "assets", listing):
                error = subprocess.CalledProcessError if failure == "502" else github.StationError
                with self.assertRaises(error):
                    github.acquire_station_lock("example/orbit", 7, "900-1-publish")
                self.assertEqual(release.names(), [])
                self.assertEqual(release.writes, [("lock", "900-1-publish"), ("delete", github.STATION_LOCK)])

    def test_two_publishers_pass_preflight_but_only_one_keeps_its_lock(self):
        release = FakeRelease()
        first, second = "900-1-publish", "901-1-publish"
        other = "conn-server-publish.lock"
        second_id = None

        def upload(*args):
            nonlocal second_id
            if args[2] == "POST":
                # Both saw an empty release. Finish the other publisher's acquisition
                # before this publisher's POST reaches GitHub.
                with patch.object(github, "STATION_LOCK", other), patch.object(github, "gh", release.gh):
                    second_id = github.acquire_station_lock("example/orbit", 7, second)
            return release.gh(*args)

        with patch.object(github, "gh", upload), patch.object(github, "assets", release.assets):
            with self.assertRaisesRegex(github.StationError, "ambiguous"):
                github.acquire_station_lock("example/orbit", 7, first)
            self.assertEqual(release.names(), [other])
            with patch.object(github, "STATION_LOCK", other):
                self.assertEqual(second_id, release.rows[0]["id"])
                github.station_locked_assets(7, second, second_id)
                github.release_station_lock("example/orbit", 7, second, second_id)
            self.assertEqual(release.names(), [])
            self.assertEqual(release.writes, [("lock", second), ("lock", first),
                                             ("delete", github.STATION_LOCK), ("delete", other)])

    def test_dual_locks_can_be_released_or_recovered_after_expiry(self):
        start = github.calendar.timegm((2026, 12, 16, 0, 0, 0))
        for expired in (False, True):
            release = FakeRelease()
            other = "conn-server-publish.lock"
            release.add(github.STATION_LOCK, b"900-1-publish\n", label="900-1-publish")
            release.add(other, b"800-1-prune\n", label="800-1-prune")
            with self.subTest(expired=expired), patch.object(github, "gh", release.gh), \
                    patch.object(github, "assets", release.assets):
                if expired:
                    github.acquire_station_lock("example/orbit", 7, "901-1-publish", wait=0,
                                                now=lambda: start + github.LOCK_STALE_SECONDS + 1)
                    self.assertEqual(release.writes, [("delete", github.STATION_LOCK), ("delete", other),
                                                     ("lock", "901-1-publish")])
                    github.release_station_lock("example/orbit", 7, "901-1-publish")
                else:
                    github.release_station_lock("example/orbit", 7, "900-1-publish")
                    self.assertEqual(release.names(), [other])
                    with patch.object(github, "STATION_LOCK", other):
                        github.release_station_lock("example/orbit", 7, "800-1-prune")
                self.assertEqual(release.names(), [])

    def test_invalid_lock_blocks_publication_and_cleanup_without_writes(self):
        folder, _ = self.stage()
        own, foreign = "900-1-publish", "800-1-prune"
        expired = "2020-01-01T00:00:00Z"
        for label, body, changes in (
            (foreign, b"800-1-prune\n", {"created_at": "synthetic-secret"}),
            (own, b"900-1-publish\n", {"created_at": "2026-02-30T00:00:00Z"}),
            (own, b"900-1-publish", {}),
            (own, b"900-1-publish\n", {"digest": None}),
            (own, b"900-1-publish\n", {"size": 0}),
            (foreign, b"synthetic-secret", {}),
            (foreign, b"900-1-publish\n", {}),
            ("", b"\n", {}),
            ("800-1-unknown", b"800-1-unknown\n", {}),
            (foreign, b"800-1-prune\n", {"state": "unknown"}),
            (foreign, b"", {"state": "starter"}),
            (own, b"900-1-publish\n", {"state": "starter"}),
            (own, b"900-1-publish\n", {"id": None}),
        ):
            with self.subTest(label=label, changes=changes):
                release = FakeRelease()
                release.add(github.STATION_LOCK, body, label=label, created_at=expired)
                release.rows[0].update(changes)
                with self.assertRaises(github.StationError) as error:
                    self.run_publish(release, folder)
                self.assertNotIn("synthetic-secret", str(error.exception))
                with patch.object(github, "gh", release.gh), patch.object(github, "assets", release.assets):
                    with self.assertRaises(github.StationError):
                        github.release_station_lock("hardimpactdev/orbit", 7, own)
                self.assertEqual(release.writes, [])

    def test_duplicate_locks_refuse_before_deleting_even_our_own(self):
        release = FakeRelease()
        release.add(github.STATION_LOCK, b"900-1-publish\n", label="900-1-publish")
        release.add(github.STATION_LOCK, b"800-1-prune\n", label="800-1-prune")
        with patch.object(github, "gh", release.gh), patch.object(github, "assets", release.assets):
            for operation in (github.acquire_station_lock, github.release_station_lock):
                with self.assertRaises(github.StationError):
                    operation("hardimpactdev/orbit", 7, "900-1-publish")
                self.assertEqual(release.writes, [])

    def test_corruption_after_acquisition_blocks_upload_and_cleanup(self):
        folder, _ = self.stage()
        release = FakeRelease()
        list_assets = release.assets
        reads = []

        def assets(release_id):
            reads.append(release_id)
            if len(reads) == 3:  # acquired and verified, now checking before the first mutation
                release.rows[0]["digest"] = None
            return list_assets(release_id)

        with patch.object(release, "assets", assets), self.assertRaises(github.StationError):
            self.run_publish(release, folder)
        self.assertEqual(release.writes, [("lock", "900-1-publish")])

    def test_wait_revalidates_lock_before_recovery(self):
        release = FakeRelease()
        release.add(github.STATION_LOCK, b"800-1-prune\n", label="800-1-prune")
        start = github.calendar.timegm((2026, 12, 16, 0, 0, 0))

        def sleep(seconds):
            release.rows[0]["label"] = "900-1-publish"

        with patch.object(github, "gh", release.gh), patch.object(github, "assets", release.assets):
            with self.assertRaises(github.StationError):
                github.acquire_station_lock("hardimpactdev/orbit", 7, "900-1-publish",
                                            sleep=sleep, now=lambda: start)
        self.assertEqual(release.writes, [])

    def test_acquire_station_lock_uploads_real_temp_file_and_cleans_up(self):
        seen = []
        release = FakeRelease()

        def fake_gh(*args, input_text=None):
            self.assertIsNone(input_text)
            self.assertEqual(args[:4], ("api", "--method", "POST", "-H"))
            input_index = args.index("--input")
            input_arg = args[input_index + 1]
            self.assertNotEqual(input_arg, "-")
            payload = Path(input_arg)
            self.assertTrue(payload.is_file())
            seen.append((payload, payload.read_bytes()))
            return release.gh(*args)

        with patch.object(github, "gh", fake_gh), patch.object(github, "assets", release.assets):
            github.acquire_station_lock("hardimpactdev/orbit", 7, "900-1-publish")

        self.assertEqual(len(seen), 1)
        payload, body = seen[0]
        self.assertEqual(body, b"900-1-publish\n")
        self.assertFalse(payload.exists())
        self.assertFalse(payload.parent.exists())

        # Temp file and directory are also cleaned up when `gh api` fails.
        failed_paths = []

        def failing_gh(*args, input_text=None):
            payload = Path(args[args.index("--input") + 1])
            self.assertTrue(payload.is_file())
            failed_paths.append(payload)
            raise subprocess.CalledProcessError(1, "gh", stderr="internal error (HTTP 500)")

        with patch.object(github, "gh", failing_gh), patch.object(github, "assets", lambda release_id: []):
            with self.assertRaises(subprocess.CalledProcessError):
                github.acquire_station_lock("hardimpactdev/orbit", 7, "900-1-publish")

        self.assertEqual(len(failed_paths), 1)
        self.assertFalse(failed_paths[0].exists())
        self.assertFalse(failed_paths[0].parent.exists())

    def test_concurrent_publications_serialize_and_neither_is_dropped(self):
        # Two runs race: the second finds the lock, waits, then publishes its own pair.
        release = FakeRelease()
        first, _ = self.stage(b"first")
        other = "6" * 40
        release.add(github.STATION_LOCK, b"899-1-prune\n", label="899-1-prune")
        waits = []

        def sleep(seconds):
            waits.append(seconds)
            release.rows = [r for r in release.rows if r["name"] != github.STATION_LOCK]

        with patch.object(github, "gh", release.gh), patch.object(github, "assets", release.assets), \
                patch.object(github.time, "sleep", sleep), \
                patch.object(github.time, "time", lambda: github.calendar.timegm((2026, 12, 16, 0, 0, 5))):
            github.station_publish(first, STATION_SHA)
        self.assertEqual(len(waits), 1)
        self.assertEqual(release.names(), sorted(github.station_names(STATION_SHA)))
        with patch.dict(os.environ, {"GITHUB_SHA": other, "GITHUB_RUN_ID": "901"}):
            second, _ = self.stage(b"second", sha=other)
            with patch.object(github, "gh", release.gh), patch.object(github, "assets", release.assets):
                github.station_publish(second, other)
        self.assertEqual(release.names(), sorted([*github.station_names(STATION_SHA), *github.station_names(other)]))

    def test_retention_keeps_twenty_complete_pairs_by_main_history(self):
        history = [f"{i:040x}" for i in range(30, 0, -1)]  # newest first
        rows, ident = [], 0
        for commit in history:
            for name in github.station_names(commit):
                ident += 1
                # Upload times run against history: retention must follow history, not time.
                rows.append({"id": ident, "name": name, "state": "uploaded", "created_at": f"2026-12-{ident % 28 + 1:02d}"})
        unknown = "f" * 40  # a later push this run cannot see: never pruned
        rows += [{"id": 900 + i, "name": n, "state": "uploaded", "created_at": "2026-12-01"}
                 for i, n in enumerate(github.station_names(unknown))]
        incomplete = history[-1]
        rows = [r for r in rows if r["name"] != github.station_names(incomplete)[1]]  # oldest lacks its sidecar
        gateway = {"id": 999, "name": f"orbit-gateway-{history[-1]}-linux-x86_64", "state": "uploaded", "created_at": "2026"}
        rows.append(gateway)
        complete = [c for c in history if c != incomplete]
        pruned = list(github.station_prunable(rows, history, {history[0]}))
        pruned_commits = [github.STATION_ASSET.fullmatch(pair[0]["name"])["commit"] for pair in pruned]
        self.assertEqual(pruned_commits, complete[github.KEEP_BUILDS:])
        for pair in pruned:
            self.assertTrue(pair[0]["name"].endswith(".sha256"))  # sidecar first
        self.assertNotIn(unknown, pruned_commits)
        self.assertNotIn(incomplete, pruned_commits)
        self.assertNotIn(gateway, [a for pair in pruned for a in pair])
        # The commit being published is protected even when history ranks it past the window.
        self.assertNotIn(complete[-1], [github.STATION_ASSET.fullmatch(p[0]["name"])["commit"]
                                        for p in github.station_prunable(rows, history, {complete[-1]})])
        # starter assets never count as complete.
        starters = [dict(r, state="starter") if r["name"].endswith(".sha256") else r for r in rows]
        self.assertEqual(list(github.station_prunable(starters, history, set())), [])

    def test_prune_deletes_only_station_assets_under_the_lock(self):
        history = [f"{i:040x}" for i in range(25, 0, -1)]
        release = FakeRelease()
        for commit in history:
            for name in github.station_names(commit):
                release.add(name, b"x")
        release.add(f"orbit-agent-{history[-1]}-linux-x86_64.tar.gz", b"agent")
        with patch.dict(os.environ, {"GITHUB_SHA": history[0]}), \
                patch.object(github, "first_parent_history", lambda sha: history), \
                patch.object(github, "gh", release.gh), patch.object(github, "assets", release.assets):
            removed = github.station_prune(history[0])
        self.assertEqual(len(removed), 2 * (len(history) - github.KEEP_BUILDS))
        self.assertIn(f"orbit-agent-{history[-1]}-linux-x86_64.tar.gz", release.names())
        self.assertNotIn(github.STATION_LOCK, release.names())
        self.assertEqual(release.writes[0], ("lock", "900-1-prune"))

    def test_station_prunable_prunes_only_stale_unprotected_station_starters(self):
        base_ts = github.calendar.timegm((2026, 12, 16, 12, 0, 0))
        now = base_ts + github.ORPHAN_STARTER_SECONDS
        stale_ts = "2026-12-16T11:59:59Z"  # age = 3601s > 1h
        boundary_ts = "2026-12-16T12:00:00Z"  # age = 3600s == 1h (kept)
        fresh_ts = "2026-12-16T12:00:01Z"  # age = 3599s < 1h (kept)

        protected_sha = "1" * 40
        in_history_sha = "2" * 40
        off_history_sha = "3" * 40
        boundary_sha = "4" * 40
        fresh_sha = "5" * 40
        bad_ts_sha = "6" * 40
        history = [protected_sha, in_history_sha, boundary_sha, fresh_sha, bad_ts_sha]

        stale_archive = {"id": 1, "name": github.station_names(in_history_sha)[0], "state": "starter", "created_at": stale_ts}
        stale_sidecar = {"id": 2, "name": github.station_names(off_history_sha)[1], "state": "starter", "created_at": stale_ts}
        boundary_starter = {"id": 3, "name": github.station_names(boundary_sha)[0], "state": "starter", "created_at": boundary_ts}
        fresh_starter = {"id": 4, "name": github.station_names(fresh_sha)[0], "state": "starter", "created_at": fresh_ts}
        protected_starter = {"id": 5, "name": github.station_names(protected_sha)[0], "state": "starter", "created_at": stale_ts}
        missing_ts = {"id": 6, "name": github.station_names(bad_ts_sha)[0], "state": "starter"}
        none_ts = {"id": 7, "name": github.station_names(bad_ts_sha)[1], "state": "starter", "created_at": None}
        int_ts = {"id": 8, "name": github.station_names("7" * 40)[0], "state": "starter", "created_at": base_ts - 10}
        date_only_ts = {"id": 9, "name": github.station_names("8" * 40)[0], "state": "starter", "created_at": "2026-12-01"}
        malformed_ts = {"id": 10, "name": github.station_names("9" * 40)[0], "state": "starter", "created_at": "2026-12-16T11:59:59+00:00"}
        # Product boundaries: ASSET, STATION_LOCK, and non-matching names are never touched.
        gateway_starter = {"id": 11, "name": f"orbit-gateway-{in_history_sha}-linux-x86_64", "state": "starter", "created_at": stale_ts}
        agent_starter = {"id": 12, "name": f"orbit-agent-{in_history_sha}-linux-x86_64.tar.gz", "state": "starter", "created_at": stale_ts}
        lock_starter = {"id": 13, "name": github.STATION_LOCK, "state": "starter", "created_at": stale_ts}
        darwin_station = {"id": 14, "name": f"orbit-station-{in_history_sha}-darwin-arm64.tar.gz", "state": "starter", "created_at": stale_ts}
        unrelated = {"id": 15, "name": "notes.txt", "state": "starter", "created_at": stale_ts}

        rows = [
            stale_archive, stale_sidecar, boundary_starter, fresh_starter, protected_starter,
            missing_ts, none_ts, int_ts, date_only_ts, malformed_ts,
            gateway_starter, agent_starter, lock_starter, darwin_station, unrelated,
        ]
        self.assertEqual(
            list(github.station_prunable(rows, history, {protected_sha}, now=now)),
            [[stale_archive], [stale_sidecar]],
        )
        # Default now=None uses time.time() in UTC epoch seconds.
        with patch.object(github.time, "time", return_value=now):
            self.assertEqual(
                list(github.station_prunable(rows, history, {protected_sha})),
                [[stale_archive], [stale_sidecar]],
            )


MAIN_SHA = "7" * 40  # the final main commit
GROUP_SHA = "6" * 40  # a merge group commit GitHub recorded under another SHA
RELEASED_TREE = "a1" * 20
REPO = "hardimpactdev/orbit"


class FakeQueue:
    """ci.yml's runs as GitHub's Actions API answers them for one released main commit: merge-group
    runs (a busy queue's included), the commits and trees they tested, and the main push runs."""

    def __init__(self, test):
        self.test = test
        self.commits = {MAIN_SHA: {"tree": {"sha": RELEASED_TREE}, "committer": {"date": "2026-12-16T20:00:00Z"}}}
        self.trees = {}
        self.groups = []  # (run, recorded attempt, jobs)
        self.mains = []
        self.listed = []

    def commit(self, sha, tree, *, parents=()):
        entry = {"tree": {"sha": tree}, "committer": {"date": "2026-12-16T19:00:00Z"}}
        if parents:
            entry["parents"] = [{"sha": p} for p in parents]
        self.commits[sha] = entry

    def group(self, run_id, head, *, tree=RELEASED_TREE, jobs=None, calls=None, attempt=1, recorded=None, **change):
        if head not in self.commits:
            self.commit(head, tree)
        run = {"id": run_id, "run_number": run_id, "run_attempt": attempt, "path": WORKFLOW, "event": "merge_group",
               "head_sha": head, "head_branch": f"gh-readonly-queue/main/pr-{run_id}-{'0' * 40}",
               "status": "completed", "conclusion": "success",
               "repository": {"full_name": REPO}, "head_repository": {"full_name": REPO}, **change}
        if calls is None:
            calls = [{"path": f"{REPO}/{name}@{head}", "sha": head, "ref": run["head_branch"]}
                     for name in (".github/workflows/station-linux-build.yml", ".github/workflows/conn-server-checks.yml")]
        record = {"id": run_id, "run_attempt": attempt, "head_sha": head, "event": run["event"], "path": run["path"],
                  "referenced_workflows": calls, **(recorded or {})}
        self.groups.append((run, record, jobs if jobs is not None else StationProtectedChecksTests.passing()))
        return run

    def main(self, run_id=900, *, status="completed", conclusion="success", jobs=None, attempt=1, **change):
        run = {"id": run_id, "run_number": run_id, "run_attempt": attempt, "path": WORKFLOW, "event": "push",
               "head_sha": MAIN_SHA, "head_branch": "main", "status": status, "conclusion": conclusion,
               "repository": {"full_name": REPO}, "head_repository": {"full_name": REPO}, **change}
        rows = jobs if jobs is not None else [{"name": github.VERDICT, "conclusion": "success"},
                                              {"name": github.CHECK, "conclusion": "success"}]
        self.mains.append((run, rows))

    def api(self, route, *args):
        if route.startswith("git/commits/"):
            return self.commits[route.removeprefix("git/commits/")]
        if route.startswith("git/trees/"):
            return {"tree": self.trees[route.removeprefix("git/trees/")]}
        for run, record, _ in self.groups:
            if route == f"actions/runs/{run['id']}":
                return run
            if route == f"actions/runs/{run['id']}/attempts/{run['run_attempt']}":
                return record
        for run, _ in self.mains:
            if route == f"actions/runs/{run['id']}":
                return run
        raise AssertionError(route)

    def pages(self, route):
        self.listed.append(route)
        if route.startswith("actions/workflows/ci.yml/runs?head_sha=") and route.endswith("&event=merge_group&per_page=100"):
            wanted = route.removeprefix("actions/workflows/ci.yml/runs?head_sha=").removesuffix("&event=merge_group&per_page=100")
            return [{"workflow_runs": [run for run, _, _ in self.groups if run["head_sha"] == wanted]}]
        if route == "actions/workflows/ci.yml/runs?event=merge_group&created=%3E%3D2026-12-09&per_page=100":
            return [{"workflow_runs": [run for run, _, _ in self.groups]}]
        if route == f"actions/workflows/ci.yml/runs?head_sha={MAIN_SHA}&event=push&per_page=100":
            return [{"workflow_runs": [run for run, _ in self.mains]}]
        for run, _, rows in self.groups:
            if route == f"actions/runs/{run['id']}/attempts/{run['run_attempt']}/jobs?per_page=100":
                return [{"jobs": rows}]
        for run, rows in self.mains:
            if route == f"actions/runs/{run['id']}/attempts/{run['run_attempt']}/jobs?per_page=100":
                return [{"jobs": rows}]
        raise AssertionError(route)


WORKFLOW = github.WORKFLOW


class StationProtectedChecksTests(unittest.TestCase):
    """github.py station-checks: the canonical merge group that tested exactly the released commit
    (or exactly its tree), and ci.yml's own run of the final main SHA. No base-tree proof, so the
    PR that adds the Station's trusted build workflow, or edits ci.yml and tools/ci-plan, can publish."""

    ENV = {"GITHUB_REPOSITORY": REPO, "GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/heads/main",
           "GITHUB_SHA": MAIN_SHA, "GITHUB_WORKFLOW_REF": f"{REPO}/.github/workflows/station-linux.yml@refs/heads/main"}

    @staticmethod
    def passing(*, station="success", reproduce="success", compare="success", required="success", verdict="success", graphs="success"):
        rows = [{"name": "Plan and format", "conclusion": "success"},
                {"name": github.VERDICT, "conclusion": verdict},
                {"name": github.CHECK, "conclusion": required}]
        for name, state in zip(github.STATION_CHECKS, (station, reproduce, compare, graphs)):
            if state is not None:
                rows.append({"name": name, "conclusion": state})
        return rows

    def queue(self):
        queue = FakeQueue(self)
        queue.main()
        return queue

    def check(self, queue, *, wait=0, clock=None, answers=None):
        polls = []

        def sleep(seconds):
            polls.append(seconds)
            if answers and len(answers) > len(polls):
                queue.mains = answers[len(polls)]
            if clock is not None:
                clock[0] += seconds

        if answers:
            queue.mains = answers[0]
        with (patch.dict(os.environ, self.ENV), patch.object(github, "api", side_effect=queue.api),
              patch.object(github, "pages", side_effect=queue.pages)):
            result = github.station_protected_checks(
                MAIN_SHA, wait=wait, sleep=sleep, now=(lambda: clock[0]) if clock is not None else (lambda: 0))
        return result, polls

    def refuses(self, queue, pattern="", **options):
        with self.assertRaisesRegex(github.StationError, pattern):
            self.check(queue, **options)

    # ---- the merge group --------------------------------------------------------------------------

    def test_the_rollout_merge_group_that_adds_the_trusted_build_and_edits_ci_publishes(self):
        """This PR adds station-linux-build.yml to TRUSTED (absent at the base) and edits ci.yml and
        tools/ci-plan. Its merge group ran its own definition at its own commit: that is the binding,
        with no base-tree comparison that such a change could never satisfy."""
        self.assertIn(".github/workflows/station-linux-build.yml", github.TRUSTED)
        queue = self.queue()
        queue.group(501, MAIN_SHA, calls=[
            {"path": f"{REPO}/{name}@{MAIN_SHA}", "sha": MAIN_SHA, "ref": "gh-readonly-queue/main/pr-147"}
            for name in github.TRUSTED if name.startswith(".github/workflows/") and name != WORKFLOW])
        result, polls = self.check(queue)
        self.assertEqual(result, {"merge_group": {"run_id": 501, "run_attempt": 1, "head_sha": MAIN_SHA},
                                  "main": {"run_id": 900, "run_attempt": 1}})
        self.assertEqual(polls, [])
        # Exact-SHA groups need no scan of the queue.
        self.assertFalse(any("created=" in route for route in queue.listed))

    def test_a_station_workflow_only_change_publishes(self):
        queue = self.queue()
        queue.group(502, MAIN_SHA, calls=[{"path": f"{REPO}/.github/workflows/station-linux-build.yml@{MAIN_SHA}",
                                           "sha": MAIN_SHA, "ref": "gh-readonly-queue/main/pr-148"}])
        self.assertEqual(self.check(queue)[0]["merge_group"]["run_id"], 502)

    def test_linux_conn_server_requires_matching_publisher_build_and_checks(self):
        ref = f"{REPO}/.github/workflows/conn-server-linux.yml@refs/heads/main"
        call = {"path": f"{REPO}/.github/workflows/conn-server-linux-build.yml@{MAIN_SHA}", "sha": MAIN_SHA}
        jobs = self.passing()[:3] + [
            {"name": f"Linux Conn Server archive / {name}", "conclusion": "success"}
            for name in ("Linux Conn Server archive", "Linux Conn Server archive (reproduce)",
                         "Linux Conn Server archive reproducibility", "Release selection graphs")
        ]
        queue = self.queue()
        queue.group(503, MAIN_SHA, calls=[call], jobs=jobs)
        self.refuses(queue)
        with patch.dict(self.ENV, GITHUB_WORKFLOW_REF=ref):
            self.assertEqual(self.check(queue)[0]["merge_group"]["run_id"], 503)
            for calls, rows in ((None, jobs), ([call], self.passing()), ([call], jobs + self.passing()[3:]),
                                ([call], jobs[:-1] + self.passing()[-1:]),
                                ([dict(call, path=call["path"] + "-forged")], jobs)):
                mixed = self.queue()
                mixed.group(503, MAIN_SHA, calls=calls, jobs=rows)
                self.refuses(mixed)
        for forged in (ref + "-forged", ref.replace("linux.yml", "linux-build.yml"),
                       ref.replace(REPO, "fork/orbit")):
            with self.assertRaises(github.StationError) as failure:
                github.station_trusted_run(MAIN_SHA, self.ENV | {"GITHUB_WORKFLOW_REF": forged})
            self.assertNotIn(forged, str(failure.exception))

    def test_forged_workflow_diagnostics_omit_untrusted_refs(self):
        marker = "synthetic-private-value"
        queue = self.queue()
        queue.group(503, MAIN_SHA, calls=[{"path": f"{REPO}/{github.STATION.build}@{marker}", "sha": MAIN_SHA}])
        with self.assertRaises(github.StationError) as failure:
            self.check(queue)
        self.assertNotIn(marker, str(failure.exception))

    def test_a_busy_batched_queue_binds_the_group_that_tested_the_released_bytes(self):
        queue = self.queue()
        # Other groups of a busy queue: other trees, one of them later and failed.
        queue.group(601, "1" * 40, tree="b1" * 20)
        queue.group(605, "2" * 40, tree="b2" * 20, conclusion="failure", jobs=self.passing(station="failure"))
        # The batch head that main received under another SHA, with exactly the released tree.
        queue.group(603, GROUP_SHA)
        result, _ = self.check(queue)
        self.assertEqual(result["merge_group"], {"run_id": 603, "run_attempt": 1, "head_sha": GROUP_SHA})
        # A requeued group of the same tree that failed later decides: fail closed.
        queue.group(607, "3" * 40, conclusion="failure", jobs=self.passing(required="failure"))
        self.refuses(queue, "not completed/success")

    def test_an_exact_sha_run_wins_over_a_group_with_the_same_tree(self):
        queue = self.queue()
        queue.group(700, GROUP_SHA)  # passed
        queue.group(650, MAIN_SHA, conclusion="failure", jobs=self.passing(station="failure"))
        self.refuses(queue, "not completed/success")

    def test_no_group_of_these_bytes_refuses_a_bypass_push(self):
        queue = self.queue()
        self.refuses(queue, "bypassed the merge queue")
        queue.group(601, GROUP_SHA, tree="b1" * 20)  # another tree
        self.refuses(queue, "bypassed the merge queue")

    def test_runs_of_another_source_never_stand_in(self):
        for change in ({"event": "pull_request"}, {"event": "push"}, {"path": ".github/workflows/station-linux.yml"},
                       {"head_branch": "feature"}, {"head_branch": "gh-readonly-queue/release/pr-1"},
                       {"repository": {"full_name": "fork/orbit"}}, {"head_repository": {"full_name": "fork/orbit"}}):
            for head in (MAIN_SHA, GROUP_SHA):
                with self.subTest(change=change, head=head):
                    queue = self.queue()
                    queue.group(800, head, **change)
                    self.refuses(queue, "bypassed the merge queue")

    def test_the_group_must_pass_the_selected_station_check_in_its_latest_attempt(self):
        cases = {
            "station check skipped": dict(jobs=self.passing(station="skipped", graphs="skipped")),
            "station check failed": dict(jobs=self.passing(station="failure")),
            "selection graphs failed": dict(jobs=self.passing(graphs="failure")),
            "station check cancelled": dict(jobs=self.passing(station="cancelled")),
            "station check absent": dict(jobs=self.passing(station=None, graphs=None)),
            "required checks failed": dict(jobs=self.passing(required="failure")),
            "verdict skipped": dict(jobs=self.passing(verdict="skipped")),
            "run failed": dict(conclusion="failure"),
            "run still going": dict(status="in_progress", conclusion=None),
            "latest attempt failed": dict(attempt=2, jobs=self.passing(station="failure")),
        }
        for label, options in cases.items():
            for head in (MAIN_SHA, GROUP_SHA):
                with self.subTest(label, head=head):
                    queue = self.queue()
                    queue.group(800, head, **options)
                    self.refuses(queue)

    def test_in_progress_merge_group_run_is_polled_until_completed(self):
        """A batched ancestor merge-group run that is still in_progress when main pushes is polled
        until completion; it succeeds if it concludes success and fails closed on timeout or failure."""
        queue = self.queue()
        queue.group(810, MAIN_SHA, status="in_progress", conclusion=None)
        calls = [0]
        orig_api = queue.api

        def advancing_api(route):
            res = orig_api(route)
            if route == "actions/runs/810":
                calls[0] += 1
                if calls[0] >= 3:
                    res = dict(res, status="completed", conclusion="success")
            return res

        clock = [0]
        polls = []

        def sleep(seconds):
            polls.append(seconds)
            clock[0] += seconds

        with (patch.dict(os.environ, self.ENV), patch.object(github, "api", side_effect=advancing_api),
              patch.object(github, "pages", side_effect=queue.pages)):
            result = github.station_protected_checks(
                MAIN_SHA, wait=github.CHECKS_POLL_SECONDS * 5, sleep=sleep, now=lambda: clock[0])
        self.assertEqual(result["merge_group"], {"run_id": 810, "run_attempt": 1, "head_sha": MAIN_SHA})
        self.assertEqual(polls, [github.CHECKS_POLL_SECONDS, github.CHECKS_POLL_SECONDS])

        # Fails closed if the deadline expires while still in_progress.
        clock = [0]
        self.refuses(queue, "not completed/success", wait=github.CHECKS_POLL_SECONDS, clock=clock)

        # Fails closed immediately once the polled run finishes with failure.
        calls[0] = 0

        def failing_api(route):
            res = orig_api(route)
            if route == "actions/runs/810":
                calls[0] += 1
                if calls[0] >= 2:
                    res = dict(res, status="completed", conclusion="failure")
            return res

        clock = [0]
        polls.clear()
        with (patch.dict(os.environ, self.ENV), patch.object(github, "api", side_effect=failing_api),
              patch.object(github, "pages", side_effect=queue.pages)):
            with self.assertRaisesRegex(github.StationError, "completed/failure"):
                github.station_protected_checks(
                    MAIN_SHA, wait=github.CHECKS_POLL_SECONDS * 5, sleep=sleep, now=lambda: clock[0])
        self.assertEqual(polls, [github.CHECKS_POLL_SECONDS])

    def test_the_group_must_have_run_trusted_workflows_at_its_own_commit(self):
        cases = {
            "station build not called": [{"path": f"{REPO}/.github/workflows/conn-server-checks.yml@{MAIN_SHA}",
                                          "sha": MAIN_SHA}],
            "called at another commit": [{"path": f"{REPO}/.github/workflows/station-linux-build.yml@{'9' * 40}",
                                          "sha": "9" * 40}],
            "untrusted workflow": [{"path": f"{REPO}/.github/workflows/station-linux.yml@{MAIN_SHA}", "sha": MAIN_SHA}],
            "another repository's workflow": [{"path": f"fork/orbit/.github/workflows/station-linux-build.yml@{MAIN_SHA}",
                                               "sha": MAIN_SHA}],
        }
        for label, calls in cases.items():
            with self.subTest(label):
                queue = self.queue()
                queue.group(800, MAIN_SHA, calls=calls)
                self.refuses(queue)
        queue = self.queue()
        queue.group(800, MAIN_SHA, recorded={"head_sha": "9" * 40})
        self.refuses(queue, "is not the merge group")

    def test_mixed_batch_merge_group_walks_identical_station_inputs_and_fails_closed(self):
        station_sha = "5" * 40
        mid_sha = "4" * 40
        station_tree = "c1" * 20
        mid_tree = "c2" * 20

        def bind_inputs(queue, tree_sha, *, server="s1", gw_ops="g1", github_pr="p1", notices="n1", wf="w1"):
            conn_t = f"conn-{server}"
            apps_t = f"apps-{server}"
            contracts_t = f"contracts-{gw_ops}-{github_pr}-{notices}"
            gh_t = f"gh-{wf}"
            wfs_t = f"wfs-{wf}"
            queue.trees[tree_sha] = [
                {"path": "conn", "sha": conn_t},
                {"path": "contracts", "sha": contracts_t},
                {"path": ".github", "sha": gh_t},
            ]
            queue.trees[conn_t] = [{"path": "apps", "sha": apps_t}]
            queue.trees[apps_t] = [{"path": "server", "sha": server}]
            queue.trees[contracts_t] = [
                {"path": "gateway-operations", "sha": gw_ops},
                {"path": "github-pr", "sha": github_pr},
                {"path": "target-notices", "sha": notices},
            ]
            queue.trees[gh_t] = [{"path": "workflows", "sha": wfs_t}]
            queue.trees[wfs_t] = [{"path": "station-linux-build.yml", "sha": wf}]

        non_station_jobs = self.passing(station=None, reproduce=None, compare=None, graphs=None)
        skipped_caller_jobs = [*non_station_jobs, {"name": "Linux Station archive", "conclusion": "skipped"}]

        # 1a. Mixed 2-PR batch (station_sha -> MAIN_SHA): MAIN_SHA omitted station-linux-build.yml
        #     from referenced_workflows, station_sha passed all 4 STATION_CHECKS, inputs match.
        queue = self.queue()
        queue.commit(station_sha, station_tree)
        queue.commit(MAIN_SHA, RELEASED_TREE, parents=(station_sha,))
        bind_inputs(queue, RELEASED_TREE)
        bind_inputs(queue, station_tree)
        queue.group(510, station_sha, tree=station_tree)
        queue.group(511, MAIN_SHA, tree=RELEASED_TREE, calls=[], jobs=non_station_jobs)
        result, _ = self.check(queue)
        self.assertEqual(result["merge_group"], {"run_id": 510, "run_attempt": 1, "head_sha": station_sha})

        # 1b. Live GitHub shape (#375 / #378): referenced_workflows STILL lists station-linux-build.yml
        #     while parent caller job `Linux Station archive` is `skipped` and all 4 child jobs are absent.
        queue = self.queue()
        queue.commit(station_sha, station_tree)
        queue.commit(MAIN_SHA, RELEASED_TREE, parents=(station_sha,))
        bind_inputs(queue, RELEASED_TREE)
        bind_inputs(queue, station_tree)
        queue.group(512, station_sha, tree=station_tree)
        queue.group(513, MAIN_SHA, tree=RELEASED_TREE, jobs=skipped_caller_jobs)
        result, _ = self.check(queue)
        self.assertEqual(result["merge_group"], {"run_id": 512, "run_attempt": 1, "head_sha": station_sha})

        # 1c. Fail closed when station-linux-build.yml is listed in referenced_workflows but caller
        #     job is NOT skipped (absent or failed), or when a child job is also present.
        for label, bad_jobs in (
            ("caller absent with referenced_workflows", non_station_jobs),
            ("caller failed", [*non_station_jobs, {"name": "Linux Station archive", "conclusion": "failure"}]),
            ("caller skipped with stray child", [*skipped_caller_jobs, {"name": github.STATION_CHECKS[0], "conclusion": "skipped"}]),
        ):
            with self.subTest(label):
                queue = self.queue()
                queue.commit(station_sha, station_tree)
                queue.commit(MAIN_SHA, RELEASED_TREE, parents=(station_sha,))
                bind_inputs(queue, RELEASED_TREE)
                bind_inputs(queue, station_tree)
                queue.group(514, station_sha, tree=station_tree)
                queue.group(515, MAIN_SHA, tree=RELEASED_TREE, jobs=bad_jobs)
                self.refuses(queue, "not one success")

        # 2. Mixed 3-PR batch (station_sha -> mid_sha -> MAIN_SHA): succeeds with both GitHub shapes.
        queue = self.queue()
        queue.commit(station_sha, station_tree)
        queue.commit(mid_sha, mid_tree, parents=(station_sha,))
        queue.commit(MAIN_SHA, RELEASED_TREE, parents=(mid_sha,))
        for t in (RELEASED_TREE, mid_tree, station_tree):
            bind_inputs(queue, t)
        queue.group(520, station_sha, tree=station_tree)
        queue.group(521, mid_sha, tree=mid_tree, jobs=skipped_caller_jobs)
        queue.group(522, MAIN_SHA, tree=RELEASED_TREE, calls=[], jobs=non_station_jobs)
        result, _ = self.check(queue)
        self.assertEqual(result["merge_group"], {"run_id": 520, "run_attempt": 1, "head_sha": station_sha})

        # 3. Any drifted Station input between station_sha and MAIN_SHA fails closed.
        for drift in ({"server": "s2"}, {"gw_ops": "g2"}, {"github_pr": "p2"}, {"wf": "w2"}):
            with self.subTest(drift=drift):
                queue = self.queue()
                queue.commit(station_sha, station_tree)
                queue.commit(MAIN_SHA, RELEASED_TREE, parents=(station_sha,))
                bind_inputs(queue, RELEASED_TREE, **drift)
                bind_inputs(queue, station_tree)
                queue.group(530, station_sha, tree=station_tree)
                queue.group(531, MAIN_SHA, tree=RELEASED_TREE, calls=[], jobs=non_station_jobs)
                self.refuses(queue, "Station inputs changed")

        # 4. Missing merge_group on an intermediate commit (bypass) fails closed.
        queue = self.queue()
        queue.commit(station_sha, station_tree)
        queue.commit(mid_sha, mid_tree, parents=(station_sha,))
        queue.commit(MAIN_SHA, RELEASED_TREE, parents=(mid_sha,))
        for t in (RELEASED_TREE, mid_tree, station_tree):
            bind_inputs(queue, t)
        queue.group(540, station_sha, tree=station_tree)
        queue.group(542, MAIN_SHA, tree=RELEASED_TREE, calls=[], jobs=non_station_jobs)
        self.refuses(queue, "bypassed the merge queue")

        # 5. A failed Station check on MAIN_SHA never falls back to an older passing ancestor.
        queue = self.queue()
        queue.commit(station_sha, station_tree)
        queue.commit(MAIN_SHA, RELEASED_TREE, parents=(station_sha,))
        bind_inputs(queue, RELEASED_TREE)
        bind_inputs(queue, station_tree)
        queue.group(550, station_sha, tree=station_tree)
        queue.group(551, MAIN_SHA, tree=RELEASED_TREE, jobs=self.passing(station="failure"))
        self.refuses(queue, "not one success")

    # ---- the exact main SHA -----------------------------------------------------------------------

    def test_a_pending_main_push_run_is_waited_for_not_lost(self):
        queue = FakeQueue(self)
        queue.group(501, MAIN_SHA)
        pending = FakeQueue(self)
        pending.main(status="in_progress", conclusion=None, jobs=[{"name": github.VERDICT, "conclusion": None}])
        verdict_green_while_building = FakeQueue(self)
        verdict_green_while_building.main(
            status="in_progress",
            conclusion=None,
            jobs=[{"name": github.VERDICT, "conclusion": "success"}, {"name": github.CHECK, "conclusion": None}],
        )
        result, polls = self.check(
            queue,
            wait=3600,
            clock=[0],
            answers=[[], pending.mains, pending.mains, verdict_green_while_building.mains],
        )
        self.assertEqual(result["main"], {"run_id": 900, "run_attempt": 1})
        self.assertEqual(polls, [github.CHECKS_POLL_SECONDS] * 3)
        with self.assertRaisesRegex(github.StationError, "has not passed Checks verdict"):
            self.check(queue, wait=120, clock=[0], answers=[pending.mains])

    def test_the_final_sha_run_must_pass_checks_verdict(self):
        def mains(*runs):
            fake = FakeQueue(self)
            for options in runs:
                fake.main(**options)
            return fake.mains

        cases = {
            "failed run without verdict": mains({"conclusion": "failure", "jobs": []}),
            "cancelled run without verdict": mains({"conclusion": "cancelled", "jobs": []}),
            "verdict skipped": mains({"jobs": [{"name": github.VERDICT, "conclusion": "skipped"},
                                               {"name": github.CHECK, "conclusion": "skipped"}]}),
            "verdict failed": mains({"jobs": [{"name": github.VERDICT, "conclusion": "failure"},
                                              {"name": github.CHECK, "conclusion": "failure"}]}),
            "in-progress run with failed verdict fails fast": mains({
                "status": "in_progress",
                "conclusion": None,
                "jobs": [{"name": github.VERDICT, "conclusion": "failure"}],
            }),
            "newer run failed": mains({}, {"run_id": 901, "conclusion": "failure", "jobs": []}),
            "latest attempt failed verdict": mains({"attempt": 2, "jobs": [{"name": github.VERDICT, "conclusion": "failure"},
                                                                           {"name": github.CHECK, "conclusion": "failure"}]}),
        }
        for label, runs in cases.items():
            with self.subTest(label):
                queue = FakeQueue(self)
                queue.group(501, MAIN_SHA)
                self.refuses(queue, answers=[runs])

    def test_untrusted_runs_refuse_before_any_lookup(self):
        for change in ({"GITHUB_EVENT_NAME": "pull_request"}, {"GITHUB_SHA": "8" * 40}, {"GITHUB_REF": "refs/heads/x"},
                       {"GITHUB_REPOSITORY": "fork/orbit"}):
            with self.subTest(change), patch.dict(os.environ, self.ENV | change), \
                    patch.object(github, "api", side_effect=AssertionError("looked up")), \
                    patch.object(github, "pages", side_effect=AssertionError("looked up")):
                with self.assertRaises(github.StationError):
                    github.station_protected_checks(MAIN_SHA, wait=0)

    def test_general_proof_reuse_is_unchanged(self):
        # proved() still requires base-tree trust (TRUSTED at the base) for every proof it reuses.
        import inspect
        source = inspect.getsource(github.proof_runs)
        self.assertIn("trusted = {path: trusted_value(base_tree, path, entries) for path in TRUSTED}", source)
        self.assertIn("tested_for_main(run, tree, base_tree, repo, trusted)", source)
        self.assertNotIn("station", inspect.getsource(github.proved).lower())


class BatchProofChainingTests(unittest.TestCase):
    """Batched main pushes (2..=MAX_BATCH_STEPS merge-group commits) chain strictly across
    canonical merge_group proofs with identical TRUSTED CI definitions and clean=False."""

    def _make_repo(self, temp: Path, count: int) -> list[str]:
        def git(*args):
            return subprocess.run(
                ["git", *args],
                cwd=temp,
                check=True,
                capture_output=True,
                text=True,
                env={
                    **os.environ,
                    "GIT_AUTHOR_NAME": "test",
                    "GIT_AUTHOR_EMAIL": "t@example.com",
                    "GIT_COMMITTER_NAME": "test",
                    "GIT_COMMITTER_EMAIL": "t@example.com",
                },
            ).stdout.strip()

        git("init", "-q")
        shas = []
        for idx in range(count):
            (temp / f"f{idx}.txt").write_text(f"step-{idx}\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-q", "-m", f"step {idx}")
            shas.append(git("rev-parse", "HEAD"))
        return shas

    def test_chains_passing_merge_group_proofs_and_fails_closed_on_gaps_or_drift(self):
        import hashlib
        import plan as ci_plan

        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            shas = self._make_repo(root, 4)  # base=shas[0], c1=shas[1], c2=shas[2], c3=shas[3]
            trees = {
                s: subprocess.run(["git", "rev-parse", f"{s}^{{tree}}"], cwd=root, check=True, capture_output=True, text=True).stdout.strip()
                for s in shas
            }
            fake_trusted = {p: f"obj-{i}" for i, p in enumerate(github.TRUSTED)}

            def fake_object_at(tree, path, entries=None):
                return fake_trusted.get(path)

            def fake_plan_paths(_root, changed, base=None):
                return (sorted(changed), base)

            def fake_outputs(orbit, _sel):
                changed = orbit
                digest = hashlib.sha256(",".join(changed).encode()).hexdigest()[:16]
                selected = sorted(f"job-{name}" for name in changed)
                return {"clean": False, "plan_digest": digest, "selected": json.dumps(selected)}

            seen_calls = []

            def fake_proved(tree, base_tree, plan_digest, *, merge_group_only=False):
                seen_calls.append((tree, base_tree, plan_digest, merge_group_only))
                return merge_group_only

            combined_digest = hashlib.sha256(b"f1.txt,f2.txt,f3.txt").hexdigest()[:16]
            wrong_digest = hashlib.sha256(b"f3.txt").hexdigest()[:16]

            with (
                patch.object(github, "trusted_value", side_effect=fake_object_at),
                patch.object(ci_plan, "plan_paths", side_effect=fake_plan_paths),
                patch.object(ci_plan, "outputs", side_effect=fake_outputs),
                patch.object(github, "proved", side_effect=fake_proved),
            ):
                # 3-commit mixed batch (e.g. code + docs) succeeds even when the final commit's
                # digest differs from combined_digest, provided every step has a canonical
                # merge_group_only=True proof and their union covers all combined push checks.
                self.assertTrue(github.proved_batch(root, shas[3], shas[0], combined_digest))
                self.assertEqual(len(seen_calls), 3)
                self.assertTrue(all(call[3] is True for call in seen_calls))
                self.assertEqual(
                    [(c[1], c[0]) for c in seen_calls],
                    [(trees[shas[0]], trees[shas[1]]), (trees[shas[1]], trees[shas[2]]), (trees[shas[2]], trees[shas[3]])],
                )

                # Mismatched combined push_digest fails closed.
                self.assertFalse(github.proved_batch(root, shas[3], shas[0], wrong_digest))

                # Single-commit push is NOT handled by proved_batch (must have >= 2 steps).
                self.assertFalse(github.proved_batch(root, shas[1], shas[0], combined_digest))

                # Exceeding max_steps fails closed.
                self.assertFalse(github.proved_batch(root, shas[3], shas[0], combined_digest, max_steps=2))

            # Combined push selecting a check NOT covered by the union of batch steps fails closed.
            def extra_combined_check(orbit, _sel):
                out = fake_outputs(orbit, _sel)
                if len(orbit) == 3:
                    selected = json.loads(out["selected"]) + ["job-cross-surface"]
                    out["selected"] = json.dumps(selected)
                return out

            with (
                patch.object(github, "trusted_value", side_effect=fake_object_at),
                patch.object(ci_plan, "plan_paths", side_effect=fake_plan_paths),
                patch.object(ci_plan, "outputs", side_effect=extra_combined_check),
                patch.object(github, "proved", return_value=True),
            ):
                self.assertFalse(github.proved_batch(root, shas[3], shas[0], combined_digest))

            # Missing proof on step 2 fails closed.
            def fail_step2(tree, base_tree, plan_digest, *, merge_group_only=False):
                return tree != trees[shas[2]]

            with (
                patch.object(github, "trusted_value", side_effect=fake_object_at),
                patch.object(ci_plan, "plan_paths", side_effect=fake_plan_paths),
                patch.object(ci_plan, "outputs", side_effect=fake_outputs),
                patch.object(github, "proved", side_effect=fail_step2),
            ):
                self.assertFalse(github.proved_batch(root, shas[3], shas[0], combined_digest))

            # Intermediate step requiring clean=True fails closed.
            def clean_on_step2(orbit, _sel):
                out = fake_outputs(orbit, _sel)
                if orbit == ["f2.txt"]:
                    out["clean"] = True
                return out

            with (
                patch.object(github, "trusted_value", side_effect=fake_object_at),
                patch.object(ci_plan, "plan_paths", side_effect=fake_plan_paths),
                patch.object(ci_plan, "outputs", side_effect=clean_on_step2),
                patch.object(github, "proved", return_value=True),
            ):
                self.assertFalse(github.proved_batch(root, shas[3], shas[0], combined_digest))

            # Intermediate step drifting a TRUSTED input fails closed.
            def drifted_trusted(tree, path, entries=None):
                if tree == trees[shas[2]] and path == github.WORKFLOW:
                    return "drifted-sha"
                return fake_trusted.get(path)

            with (
                patch.object(github, "trusted_value", side_effect=drifted_trusted),
                patch.object(ci_plan, "plan_paths", side_effect=fake_plan_paths),
                patch.object(ci_plan, "outputs", side_effect=fake_outputs),
                patch.object(github, "proved", return_value=True),
            ):
                self.assertFalse(github.proved_batch(root, shas[3], shas[0], combined_digest))

    def test_chained_steps_need_merge_group_runs_built_on_the_previous_step(self):
        """Through the real proof lookup, each step's merge group run must be the step commit itself,
        on a gh-readonly-queue/main branch, whose first parent's tree is the previous step's tree."""
        import hashlib
        import plan as ci_plan

        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            shas = self._make_repo(root, 3)

            def git(*args):
                return subprocess.run(["git", *args], cwd=root, check=True, capture_output=True,
                                      text=True).stdout.strip()

            def commit(sha):
                parents = git("rev-list", "--parents", "-n", "1", sha).split()[1:]
                return {"sha": sha, "tree": {"sha": git("rev-parse", f"{sha}^{{tree}}")},
                        "parents": [{"sha": parent} for parent in parents]}

            def outputs(orbit, _sel):
                digest = hashlib.sha256(",".join(orbit).encode()).hexdigest()[:16]
                return {"clean": False, "plan_digest": digest, "selected": json.dumps([f"job-{n}" for n in orbit])}

            combined = outputs(["f1.txt", "f2.txt"], None)["plan_digest"]

            def lookup(change_commit=None, later_page=None, branch="gh-readonly-queue/main/pr-7-x"):
                runs = {}
                for run_id, sha in enumerate(shas[1:], start=100):
                    step = outputs([f"f{run_id - 99}.txt"], None)["plan_digest"]
                    parent_tree = commit(f"{sha}~1")["tree"]["sha"]
                    name = github.proof_name(commit(sha)["tree"]["sha"], parent_tree, step)
                    runs[name] = {"id": run_id, "event": "merge_group", "path": github.WORKFLOW, "run_attempt": 1,
                                  "head_sha": sha, "head_branch": branch, "head_repository": None}
                by_id = {run["id"]: run for run in runs.values()}

                def api(route, *args):
                    if route.startswith("actions/runs/"):
                        return by_id[int(route.removeprefix("actions/runs/"))]
                    if route.startswith("git/commits/"):
                        sha = route.removeprefix("git/commits/")
                        answer = commit(sha)
                        return change_commit(sha, answer) if change_commit else answer
                    raise AssertionError(route)

                def pages(route):
                    if route.startswith("actions/artifacts?name="):
                        name = route.removeprefix("actions/artifacts?name=").split("&")[0]
                        run = runs.get(name)
                        first = {"artifacts": [{"expired": False, "name": name, "workflow_run": {"id": run["id"]}}]
                                 if run else []}
                        return [first, later_page] if later_page is not None else [first]
                    if "/jobs" in route:
                        return [{"jobs": [{"name": github.CHECK, "conclusion": "success"}]}]
                    raise AssertionError(route)

                with (
                    patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                    patch.object(github, "trusted_value", side_effect=lambda tree, path, entries=None: f"obj:{path}"),
                    patch.object(ci_plan, "plan_paths", side_effect=lambda _r, changed, base=None: (sorted(changed), base)),
                    patch.object(ci_plan, "outputs", side_effect=outputs),
                    patch.object(github, "api", side_effect=api),
                    patch.object(github, "pages", side_effect=pages),
                ):
                    return github.proved_batch(root, shas[2], shas[0], combined)

            self.assertTrue(lookup())
            self.assertTrue(lookup(later_page={"artifacts": []}))
            # The second step's group claims a first parent whose tree is not the first step's tree.
            other = shas[0]
            self.assertFalse(lookup(change_commit=lambda sha, c: {**c, "parents": [{"sha": other}]}
                                    if sha == shas[2] else c))
            # A step's commit or its first parent answered malformed.
            self.assertFalse(lookup(change_commit=lambda sha, c: {**c, "parents": None} if sha == shas[1] else c))
            self.assertFalse(lookup(change_commit=lambda sha, c: {**c, "sha": shas[0]} if sha == shas[2] else c))
            self.assertFalse(lookup(change_commit=lambda sha, c: {k: v for k, v in c.items() if k != "tree"}
                                    if sha == shas[0] else c))
            # A group of another queue never proves a step.
            self.assertFalse(lookup(branch="gh-readonly-queue/release/pr-7-x"))
            # A malformed later page of a step's artifacts ends the batch lookup unproved.
            with self.assertRaises(github.Malformed):
                lookup(later_page={"artifacts": None})


class TwoReleases:
    """GitHub with both rolling releases, faked at the `gh` boundary so release-ID lookup, asset
    listing, uploads, deletes, the Station lock and creation all run through github.py's own code.
    Every write records the tag of the release it touched."""

    def __init__(self, repo="hardimpactdev/orbit"):
        self.repo = repo
        self.releases = {}  # tag -> {"id", "rows"}
        self.writes = []  # (tag, action, name)
        self.next_id = 5000
        self.created = []
        self.wrong_tag = None  # serve this tag_name on every lookup

    def release(self, tag):
        if tag not in self.releases:
            self.next_id += 1
            self.releases[tag] = {"id": self.next_id, "rows": []}
        return self.releases[tag]

    def add(self, tag, name, data, state="uploaded", created_at="2026-12-16T00:00:00Z", label=""):
        self.next_id += 1
        self.release(tag)["rows"].append({
            "id": self.next_id, "name": name, "state": state, "label": label, "created_at": created_at,
            "digest": "sha256:" + github.hashlib.sha256(data).hexdigest(), "data": data})
        return self.next_id

    def by_id(self, release_id):
        return next((tag, r) for tag, r in self.releases.items() if r["id"] == release_id)

    def names(self, tag):
        return sorted(row["name"] for row in self.releases.get(tag, {"rows": []})["rows"])

    def snapshot(self, tag):
        return [dict(row) for row in self.releases.get(tag, {"rows": []})["rows"]]

    def gh(self, *args, input_text=None):
        args = list(args)
        prefix = f"repos/{self.repo}/"
        if args[:2] == ["release", "create"]:
            self.created.append((args[2], args[args.index("--title") + 1], args[args.index("--notes") + 1]))
            self.release(args[2])
            return ""
        if args[:2] == ["release", "upload"]:
            tag, path = args[2], Path(args[-1])
            if tag not in self.releases:
                raise subprocess.CalledProcessError(1, "gh", stderr="release not found (HTTP 404)")
            if any(row["name"] == path.name for row in self.releases[tag]["rows"]):
                raise subprocess.CalledProcessError(1, "gh", stderr="already_exists (HTTP 422)")
            self.writes.append((tag, "upload", path.name))
            self.add(tag, path.name, path.read_bytes())
            return ""
        if args[:3] == ["api", "--method", "DELETE"]:
            asset_id = int(args[3].rsplit("/", 1)[1])
            for tag, release in self.releases.items():
                row = next((row for row in release["rows"] if row["id"] == asset_id), None)
                if row is not None:
                    release["rows"].remove(row)
                    self.writes.append((tag, "delete", row["name"]))
                    return ""
            raise subprocess.CalledProcessError(1, "gh", stderr="Not Found (HTTP 404)")
        if args[:3] == ["api", "--method", "POST"]:
            url = args[5]
            release_id = int(url.split("/releases/", 1)[1].split("/", 1)[0])
            query = dict(part.split("=", 1) for part in url.split("?", 1)[1].split("&"))
            tag, release = self.by_id(release_id)
            if any(row["name"] == query["name"] for row in release["rows"]):
                raise subprocess.CalledProcessError(1, "gh", stderr="already_exists (HTTP 422)")
            self.writes.append((tag, "lock", query["label"]))
            self.add(tag, query["name"], Path(args[7]).read_bytes(), label=query["label"],
                     created_at=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()))
            return json.dumps({"id": self.next_id})
        if args[0] == "api" and args[1].startswith(prefix):
            path = args[1][len(prefix):]
            if path.startswith("releases/tags/"):
                tag = path.removeprefix("releases/tags/")
                if tag not in self.releases:
                    raise subprocess.CalledProcessError(1, "gh", stderr="Not Found (HTTP 404)")
                return json.dumps({"id": self.releases[tag]["id"], "tag_name": self.wrong_tag or tag})
            if path.endswith("/assets?per_page=100"):
                _, release = self.by_id(int(path.split("/")[1]))
                return json.dumps([[{k: v for k, v in row.items() if k != "data"} for row in release["rows"]]])
            if path.startswith("releases/"):
                release_id = int(path.split("/")[1])
                return json.dumps({"upload_url": f"https://uploads.github.com/{prefix}releases/{release_id}"
                                                 "/assets{?name,label}"})
        raise AssertionError(f"unexpected gh call {args}")


class RehearsalChannelTests(unittest.TestCase):
    """builds-rehearsal: its own fixed tag and its own switch. Turning it on never enables or stands
    in for builds-main, and a rehearsal never reads, writes or prunes a builds-main asset."""

    SHA = "a" * 40

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = Path(directory.name)
        self.switches(main=True, rehearsal=False)
        for patcher in (patch.dict(os.environ, STATION_ENV | {"GITHUB_SHA": self.SHA}),
                        patch.object(github.time, "sleep", lambda seconds: None)):
            patcher.start()
            self.addCleanup(patcher.stop)

    def switches(self, *, main, rehearsal):
        path = self.tmp / f"publishing-{main}-{rehearsal}.json"
        path.write_text(json.dumps({"builds-main": main, "builds-rehearsal": rehearsal,
                                    "static-php": False, "core-yaml-nightly": False}))
        patcher = patch.object(github.publishing, "FILE", path)
        patcher.start()
        self.addCleanup(patcher.stop)

    def fleet(self):
        """Both releases exist; builds-main already holds this commit's Gateway pair and a full
        retention window, so any cross-channel read, retry or prune would show."""
        fake = TwoReleases()
        gateway = f"orbit-gateway-{self.SHA}-linux-x86_64"
        main_bytes = b"production gateway"
        fake.add(github.TAG, gateway, main_bytes)
        fake.add(github.TAG, f"{gateway}.sha256",
                 f"{github.hashlib.sha256(main_bytes).hexdigest()}  {gateway}\n".encode())
        for i in range(github.KEEP_BUILDS + 3):
            name = f"orbit-gateway-{i:040x}-linux-x86_64"
            fake.add(github.TAG, name, b"old", created_at=f"2026-11-{i + 1:02}T00:00:00Z")
            fake.add(github.TAG, f"{name}.sha256", b"old", created_at=f"2026-11-{i + 1:02}T00:00:00Z")
        archive, sidecar = github.station_names(self.SHA)
        fake.add(github.TAG, archive, b"production station")
        fake.add(github.TAG, sidecar, b"production sidecar")
        fake.release(github.REHEARSAL_TAG)
        return fake, gateway

    def stage_gateway(self, data=b"rehearsal gateway"):
        folder = Path(tempfile.mkdtemp(dir=self.tmp))
        name = f"orbit-gateway-{self.SHA}-linux-x86_64"
        (folder / name).write_bytes(data)
        (folder / f"{name}.sha256").write_text(f"{github.hashlib.sha256(data).hexdigest()}  {name}\n")
        return folder

    def stage_station(self, data=b"rehearsal station"):
        folder = Path(tempfile.mkdtemp(dir=self.tmp))
        archive, sidecar = github.station_names(self.SHA)
        (folder / archive).write_bytes(data)
        (folder / sidecar).write_bytes(github.station_sidecar(github.hashlib.sha256(data).hexdigest(), archive))
        return folder

    def test_the_two_channels_are_fixed_and_distinct(self):
        self.assertEqual((github.MAIN.tag, github.MAIN.switch), ("builds-main", "builds-main"))
        self.assertEqual((github.REHEARSAL.tag, github.REHEARSAL.switch), ("builds-rehearsal", "builds-rehearsal"))
        self.assertEqual(github.TAG, "builds-main")
        self.assertEqual(github.REHEARSAL_TAG, "builds-rehearsal")
        self.assertIn("builds-rehearsal", github.publishing.PUBLISHERS)
        self.assertIs(github.channel_for(False), github.MAIN)
        self.assertIs(github.channel_for(True), github.REHEARSAL)
        # Production defaults: every publisher targets builds-main unless told otherwise.
        for function in (github.publish, github.station_publish, github.station_prune, github.rolling_release,
                         github.upload, github.station_actions, github.download_url):
            self.assertIs(inspect.signature(function).parameters["channel"].default, github.MAIN, function)

    def test_the_checked_in_rehearsal_switch_is_off(self):
        checked_in = Path(github.publishing.__file__).resolve().parent / "publishing.json"
        self.assertFalse(github.publishing.load(checked_in)["builds-rehearsal"])

    def test_rehearsal_refuses_before_any_read_or_write_while_its_own_switch_is_off(self):
        # builds-main on does not authorize a rehearsal.
        fake, _ = self.fleet()
        before = fake.snapshot(github.TAG)
        with patch.object(github, "gh", fake.gh):
            for label, call in (
                    ("publish", lambda: github.publish(self.stage_gateway(), self.SHA, ["orbit-gateway"],
                                                       channel=github.REHEARSAL)),
                    ("station-publish", lambda: github.station_publish(self.stage_station(), self.SHA,
                                                                       channel=github.REHEARSAL)),
                    ("station-prune", lambda: github.station_prune(self.SHA, channel=github.REHEARSAL))):
                with self.subTest(label):
                    with self.assertRaisesRegex(github.publishing.PublishingError, "builds-rehearsal is off"):
                        call()
        self.assertEqual(fake.writes, [])
        self.assertEqual(fake.created, [])
        self.assertEqual(fake.snapshot(github.TAG), before)

    def test_rehearsal_on_never_enables_builds_main(self):
        self.switches(main=False, rehearsal=True)
        fake, _ = self.fleet()
        before = fake.snapshot(github.TAG)
        with patch.object(github, "gh", fake.gh):
            for label, call in (
                    ("publish", lambda: github.publish(self.stage_gateway(), self.SHA, ["orbit-gateway"])),
                    ("station-publish", lambda: github.station_publish(self.stage_station(), self.SHA)),
                    ("station-prune", lambda: github.station_prune(self.SHA)),
                    ("explicit main", lambda: github.publish(self.stage_gateway(), self.SHA, ["orbit-gateway"],
                                                             channel=github.MAIN))):
                with self.subTest(label):
                    with self.assertRaisesRegex(github.publishing.PublishingError, "builds-main is off"):
                        call()
        self.assertEqual(fake.writes, [])
        self.assertEqual(fake.snapshot(github.TAG), before)

    def test_a_forged_channel_cannot_borrow_the_rehearsal_switch_for_builds_main(self):
        self.switches(main=False, rehearsal=True)
        forged = github.Channel(github.TAG, "builds-rehearsal", "Main builds", github.NOTES)
        fake, _ = self.fleet()
        with patch.object(github, "gh", fake.gh):
            with self.assertRaisesRegex(github.publishing.PublishingError, "unknown release channel"):
                github.publish(self.stage_gateway(), self.SHA, ["orbit-gateway"], channel=forged)
            with self.assertRaisesRegex(github.publishing.PublishingError, "unknown release channel"):
                github.station_publish(self.stage_station(), self.SHA, channel=forged)
        self.assertEqual(fake.writes, [])

    def test_rehearsal_publish_uploads_retries_and_prunes_only_builds_rehearsal(self):
        self.switches(main=True, rehearsal=True)
        fake, gateway = self.fleet()
        before = fake.snapshot(github.TAG)
        # A full rehearsal retention window plus three older pairs, all on builds-rehearsal.
        for i in range(github.KEEP_BUILDS + 3):
            name = f"orbit-gateway-{i + 100:040x}-linux-x86_64"
            fake.add(github.REHEARSAL_TAG, name, b"r", created_at=f"2026-10-{i + 1:02}T00:00:00Z")
            fake.add(github.REHEARSAL_TAG, f"{name}.sha256", b"r", created_at=f"2026-10-{i + 1:02}T00:00:00Z")
        with patch.object(github, "gh", fake.gh):
            github.publish(self.stage_gateway(), self.SHA, ["orbit-gateway"], channel=github.REHEARSAL)
        self.assertEqual(fake.snapshot(github.TAG), before)
        self.assertEqual({tag for tag, _, _ in fake.writes}, {github.REHEARSAL_TAG})
        # Its own bytes, not production's: builds-main's published pair was neither read nor reused.
        self.assertEqual(fake.writes[:2], [(github.REHEARSAL_TAG, "upload", gateway),
                                           (github.REHEARSAL_TAG, "upload", f"{gateway}.sha256")])
        rehearsal_rows = {row["name"]: row for row in fake.snapshot(github.REHEARSAL_TAG)}
        self.assertEqual(rehearsal_rows[gateway]["data"], b"rehearsal gateway")
        self.assertEqual(len([w for w in fake.writes if w[1] == "delete"]), 8)  # 24 complete pairs, keep 20
        self.assertTrue(all(w[2].startswith("orbit-gateway-") and w[2] != gateway
                            for w in fake.writes if w[1] == "delete"))

        # A retry pairs the checksum with the rehearsal release's own published digest.
        rehearsal_digest = rehearsal_rows[gateway]["digest"]
        release = fake.releases[github.REHEARSAL_TAG]
        release["rows"] = [row for row in release["rows"] if row["name"] != f"{gateway}.sha256"]
        fake.writes.clear()
        folder = self.stage_gateway(b"different rebuilt bytes")
        with patch.object(github, "gh", fake.gh):
            github.publish(folder, self.SHA, ["orbit-gateway"], channel=github.REHEARSAL)
        self.assertEqual(fake.writes, [(github.REHEARSAL_TAG, "upload", f"{gateway}.sha256")])
        self.assertEqual((folder / f"{gateway}.sha256").read_text(),
                         f"{rehearsal_digest.removeprefix('sha256:')}  {gateway}\n")
        self.assertEqual(fake.snapshot(github.TAG), before)

    def test_production_publish_ignores_rehearsal_assets(self):
        self.switches(main=True, rehearsal=True)
        fake, gateway = self.fleet()
        # Remove production's checksum: production must finish its pair from builds-main's own digest,
        # never the rehearsal release's identically named asset.
        main = fake.releases[github.TAG]
        main["rows"] = [row for row in main["rows"] if row["name"] != f"{gateway}.sha256"]
        fake.add(github.REHEARSAL_TAG, gateway, b"rehearsal gateway")
        fake.add(github.REHEARSAL_TAG, f"{gateway}.sha256", b"rehearsal sidecar")
        rehearsal_before = fake.snapshot(github.REHEARSAL_TAG)
        folder = self.stage_gateway(b"rebuild")
        with patch.object(github, "gh", fake.gh):
            github.publish(folder, self.SHA, ["orbit-gateway"])
        self.assertEqual(fake.snapshot(github.REHEARSAL_TAG), rehearsal_before)
        self.assertEqual({tag for tag, _, _ in fake.writes}, {github.TAG})
        production = github.hashlib.sha256(b"production gateway").hexdigest()
        self.assertEqual((folder / f"{gateway}.sha256").read_text(), f"{production}  {gateway}\n")

    def test_rehearsal_station_publish_and_prune_stay_on_builds_rehearsal(self):
        self.switches(main=True, rehearsal=True)
        fake, _ = self.fleet()
        archive, sidecar = github.station_names(self.SHA)
        history = [self.SHA] + [f"{i + 1:040x}" for i in range(github.KEEP_BUILDS + 2)]
        for commit in history[1:]:
            for name in github.station_names(commit):
                fake.add(github.REHEARSAL_TAG, name, b"r")
                fake.add(github.TAG, name, b"m")
        before = fake.snapshot(github.TAG)
        with patch.object(github, "gh", fake.gh), patch.object(github, "first_parent_history", lambda sha: history):
            # builds-main already has this commit's pair with other bytes; a rehearsal ignores it.
            digest = github.station_publish(self.stage_station(), self.SHA, channel=github.REHEARSAL)
            removed = github.station_prune(self.SHA, channel=github.REHEARSAL)
        self.assertEqual(digest, github.hashlib.sha256(b"rehearsal station").hexdigest())
        self.assertEqual(fake.snapshot(github.TAG), before)
        self.assertEqual({tag for tag, _, _ in fake.writes}, {github.REHEARSAL_TAG})
        self.assertIn(archive, fake.names(github.REHEARSAL_TAG))
        self.assertIn(sidecar, fake.names(github.REHEARSAL_TAG))
        self.assertEqual(len(removed), 6)  # 23 complete pairs, keep 20
        self.assertNotIn(github.STATION_LOCK, fake.names(github.REHEARSAL_TAG))
        self.assertNotIn(github.STATION_LOCK, fake.names(github.TAG))

        # The same pair on builds-main with other bytes still refuses production: immutability holds per channel.
        with patch.object(github, "gh", fake.gh):
            with self.assertRaisesRegex(github.StationError, "immutable"):
                github.station_publish(self.stage_station(), self.SHA)
        self.assertEqual(fake.snapshot(github.TAG), before)

    def test_rolling_release_creates_and_resolves_only_its_own_tag(self):
        self.switches(main=True, rehearsal=True)
        fake = TwoReleases()
        fake.release(github.TAG)
        with patch.object(github, "gh", fake.gh):
            rehearsal_id = github.rolling_release(fake.repo, self.SHA, channel=github.REHEARSAL)
            main_id = github.rolling_release(fake.repo, self.SHA)
        self.assertEqual(fake.created, [(github.REHEARSAL_TAG, "Rehearsal builds", github.REHEARSAL_NOTES)])
        self.assertEqual(rehearsal_id, fake.releases[github.REHEARSAL_TAG]["id"])
        self.assertEqual(main_id, fake.releases[github.TAG]["id"])
        self.assertNotEqual(rehearsal_id, main_id)
        fake.wrong_tag = github.TAG
        with patch.object(github, "gh", fake.gh), self.assertRaisesRegex(ValueError, "for tag builds-rehearsal"):
            github.rolling_release(fake.repo, self.SHA, channel=github.REHEARSAL)

    def test_download_urls_name_their_own_release(self):
        name = github.station_names(self.SHA)[0]
        self.assertEqual(github.download_url(name),
                         f"https://github.com/hardimpactdev/orbit/releases/download/builds-main/{name}")
        self.assertEqual(github.download_url(name, github.REHEARSAL),
                         f"https://github.com/hardimpactdev/orbit/releases/download/builds-rehearsal/{name}")

    def test_the_command_line_defaults_to_builds_main_and_opts_in_with_rehearsal(self):
        cases = [
            (["publish", "assets", self.SHA, '["orbit-gateway"]'], "publish", github.MAIN),
            (["publish", "assets", self.SHA, '["orbit-gateway"]', "--rehearsal"], "publish", github.REHEARSAL),
            (["station-publish", "dir", self.SHA], "station_publish", github.MAIN),
            (["station-publish", "dir", self.SHA, "--rehearsal"], "station_publish", github.REHEARSAL),
            (["station-prune", self.SHA], "station_prune", github.MAIN),
            (["station-prune", self.SHA, "--rehearsal"], "station_prune", github.REHEARSAL),
        ]
        for argv, target, channel in cases:
            with self.subTest(argv), patch.object(sys, "argv", ["github.py", *argv]), \
                    patch.object(github, target, return_value=[]) as called, patch("builtins.print"):
                github.main()
                self.assertIs(called.call_args.kwargs["channel"], channel)


if __name__ == "__main__":
    unittest.main()


class ReleaseBaseTests(unittest.TestCase):
    """github.py release-base: the trusted baseline is the last Hub promotion, never a failed push."""

    HEAD = "c" * 40
    BEFORE = "b" * 40
    SOURCE = "a" * 40

    def manifest(self, **overrides):
        value = {"schema": "orbit-release-manifest/1", "outcome": "candidate", "source_commit": self.SOURCE}
        value.update(overrides)
        return json.dumps(value, sort_keys=True).encode()

    def resolve(self, data, status="ahead", before=None, digest=None):
        import hashlib

        digest = hashlib.sha256(data).hexdigest() if digest is None else digest
        seen = []

        def compare(base, head):
            seen.append((base, head))
            return status

        found = github.release_base(self.HEAD, self.BEFORE if before is None else before, digest,
                                    fetch=lambda _: data, compare=compare)
        return found, seen

    def test_promoted_source_commit_is_the_base_not_the_push_before(self):
        found, seen = self.resolve(self.manifest())
        self.assertEqual(found["base"], self.SOURCE)
        self.assertEqual(found["kind"], "promoted")
        self.assertEqual(seen, [(self.SOURCE, self.HEAD)])

    def test_promotion_of_head_itself_is_identical(self):
        found, _ = self.resolve(self.manifest(), status="identical")
        self.assertEqual(found["base"], self.SOURCE)

    def test_no_promotion_falls_back_to_the_push_base_only(self):
        fetch = lambda _: self.fail("must not fetch without a promotion digest")  # noqa: E731
        found = github.release_base(self.HEAD, self.BEFORE, "", fetch=fetch, compare=None)
        self.assertEqual(found, {"base": self.BEFORE, "kind": "push", "promoted_sha256": ""})
        for before in ("", "0" * 40, None):
            with self.subTest(before=before):
                found = github.release_base(self.HEAD, before, None, fetch=fetch, compare=None)
                self.assertEqual(found["kind"], "all")
                self.assertEqual(found["base"], "all")

    def test_refuses_an_untrustworthy_promotion(self):
        good = self.manifest()
        cases = {
            "digest mismatch": dict(data=good, digest="f" * 64),
            "not a digest": dict(data=good, digest="xyz"),
            "diverged predecessor": dict(data=good, status="diverged"),
            "predecessor after head": dict(data=good, status="behind"),
            "preview manifest": dict(data=self.manifest(outcome="preview")),
            "other schema": dict(data=self.manifest(schema="orbit-release-manifest/0")),
            "short source": dict(data=self.manifest(source_commit="abc")),
            "not json": dict(data=b"not json"),
        }
        for label, kwargs in cases.items():
            with self.subTest(label):
                with self.assertRaises(github.BaselineError):
                    self.resolve(**kwargs)

    def test_refuses_a_bad_head(self):
        with self.assertRaises(github.BaselineError):
            github.release_base("HEAD", self.BEFORE, "", fetch=None, compare=None)

    def test_fetch_promoted_keeps_only_matching_bytes(self):
        import hashlib

        data = self.manifest()
        digest = hashlib.sha256(data).hexdigest()

        def fake_gh(*args, input_text=None):
            folder = Path(args[args.index("--dir") + 1])
            name = args[args.index("--pattern") + 1]
            self.assertEqual(name, f"orbit-release-manifest-{digest}.json")
            self.assertIn(github.PROMOTED_TAG, args)
            (folder / name).write_bytes(payload)
            return ""

        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory) / "promoted.json"
            payload = data
            with patch.object(github, "gh", fake_gh):
                self.assertEqual(github.fetch_promoted(digest, out, "example/orbit"), data)
            self.assertEqual(out.read_bytes(), data)
            out.unlink()
            payload = data + b" "
            with patch.object(github, "gh", fake_gh), self.assertRaises(github.BaselineError):
                github.fetch_promoted(digest, out, "example/orbit")
            self.assertFalse(out.exists())


class StationBuildTests(unittest.TestCase):
    """github.py station-build: the Linux Station producer a release candidate binds."""

    SHA = "d" * 40

    def run_record(self, status="completed", attempt=2, **overrides):
        record = {"id": 777, "run_number": 12, "path": github.STATION_WORKFLOW, "event": "push",
                  "head_sha": self.SHA, "head_branch": "main", "status": status, "run_attempt": attempt,
                  "repository": {"full_name": github.STATION_REPOSITORY},
                  "head_repository": {"full_name": github.STATION_REPOSITORY}}
        record.update(overrides)
        return record

    def resolve(self, runs, jobs, assets=None, **kwargs):
        runs = list(runs)
        clock = {"t": 0.0}
        archive, sidecar = github.station_names(self.SHA)
        data = b"station bytes"
        assets = assets if assets is not None else {
            archive: data, sidecar: github.station_sidecar(hashlib.sha256(data).hexdigest(), archive)}
        state = {"i": 0}

        def pages(path):
            return [{"workflow_runs": [runs[min(state["i"], len(runs) - 1)]]}]

        def api(path):
            run = runs[min(state["i"], len(runs) - 1)]
            state["i"] += 1
            return run

        def sleep(seconds):
            clock["t"] += seconds

        with patch.object(github, "pages", pages), patch.object(github, "api", api), \
                patch.object(github, "attempt_jobs", lambda run_id, attempt: jobs):
            return github.station_build(self.SHA, sleep=sleep, now=lambda: clock["t"],
                                        download=lambda name: assets[name], **kwargs)

    def test_verified_publication_binds_run_attempt_and_digest(self):
        found = self.resolve([self.run_record(status="in_progress"), self.run_record()],
                             {"Select Linux Station": ["success"], "Verify Linux Station archive": ["success"]})
        self.assertEqual(found, {"selected": True, "run_id": 777, "run_attempt": 2,
                                 "workflow": github.STATION_WORKFLOW,
                                 "sha256": hashlib.sha256(b"station bytes").hexdigest(),
                                 "asset": f"orbit-station-{self.SHA}-linux-x86_64.tar.gz"})

    def test_publisher_jobs_must_match_the_workflow(self):
        workflow = ".github/workflows/conn-server-linux.yml"
        jobs = {"Select Linux Conn Server": ["success"], "Verify Linux Conn Server archive": ["success"]}
        found = self.resolve([self.run_record(path=workflow)], jobs)
        self.assertTrue(found["selected"])
        self.assertEqual(found["workflow"], workflow)
        with self.assertRaises(github.StationError):
            self.resolve([self.run_record()], jobs)
        with self.assertRaises(github.StationError):
            self.resolve([self.run_record(path=workflow + "@main")], jobs, wait=0)
        jobs["Verify Linux Station archive"] = jobs.pop("Verify Linux Conn Server archive")
        with self.assertRaises(github.StationError):
            self.resolve([self.run_record(path=workflow)], jobs)

    def test_nothing_published_is_reported_not_invented(self):
        found = self.resolve([self.run_record()], {"Select Linux Station": ["success"],
                                                    "Verify Linux Station archive": ["skipped"]})
        self.assertIs(found["selected"], False)

    def test_refusals(self):
        archive, sidecar = github.station_names(self.SHA)
        ok_jobs = {"Select Linux Station": ["success"], "Verify Linux Station archive": ["success"]}
        with self.assertRaisesRegex(github.StationError, "Select Linux Station"):
            self.resolve([self.run_record()], {"Select Linux Station": ["failure"]})
        with self.assertRaisesRegex(github.StationError, "does not state"):
            self.resolve([self.run_record()], ok_jobs,
                         assets={archive: b"other", sidecar: github.station_sidecar("0" * 64, archive)})
        with self.assertRaisesRegex(github.StationError, "has not completed"):
            self.resolve([self.run_record(status="in_progress")], ok_jobs, wait=60)
        with self.assertRaisesRegex(github.StationError, "not a full lowercase commit"):
            github.station_build("HEAD")
