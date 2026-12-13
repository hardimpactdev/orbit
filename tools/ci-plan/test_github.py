import os
import subprocess
import sys
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import github

# The evidence #132 left: its head commit and branch, main before it, and the merge its run tested.
HEAD = "ddef4cc8d83b6cf12e9b590e8afdd46454b7052f"
BASE = "c8d75c4cbb968243f7651da029c0cff11e3a92b2"
MERGE = "4a16d9c60b3fe88376e286d2547ebaf6b90d620f"
BRANCH = "refactor/rust-agent-cli-staging"
QUOTED = "example%3Arefactor%2Frust-agent-cli-staging"


class GitHubTests(unittest.TestCase):
    def setUp(self):
        # The write mechanics below run as after a reviewed opt-in (publishing.json).
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        switches = Path(directory.name) / "publishing.json"
        switches.write_text('{"builds-main": true, "static-php": false, "core-yaml-nightly": false}')
        patcher = patch.object(github.publishing, "FILE", switches)
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_publish_refuses_before_any_write_while_builds_main_is_off(self):
        sha = "a" * 40
        with tempfile.TemporaryDirectory() as directory:
            off = Path(directory) / "publishing.json"
            off.write_text('{"builds-main": false, "static-php": false, "core-yaml-nightly": false}')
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
        return trees

    def fake_github(self, *, event="pull_request", head="example/orbit", path=github.WORKFLOW,
                    conclusion="success", base_ref="main", pr_head=None, landed_tree=None,
                    head_changes=None, merge_changes=None, base_missing=(), head_branch=BRANCH,
                    pulls=False, head_is_tree=False, artifact_digest=None, expired=False,
                    calls=None, attempt=None, branch_pulls=((132,),), pull=None, events=("merged",),
                    parents=None, merge_tree=None, parent_tree=None, failing=None):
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
        commits = {HEAD: {"tree": {"sha": head_tree}},
                   BASE: {"tree": {"sha": parent_tree or base_tree}},
                   MERGE: {"tree": {"sha": merge_tree or tree},
                           "parents": [{"sha": sha} for sha in (parents or (BASE, HEAD))]},
                   "landed-sha": {"tree": {"sha": landed_tree or tree}}}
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
        jobs = {"jobs": [{"name": github.CHECK, "conclusion": conclusion}]}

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

    def test_a_merged_pull_requests_run_proves_the_tree_from_its_recorded_merge(self):
        # #132: GitHub no longer lists the pull request on the run, the merge is recorded on the attempt.
        self.assertTrue(self.proved())
        # GitHub still listing it changes nothing.
        self.assertTrue(self.proved(pulls=True))
        # Skipped callers may or may not be recorded; every recorded one must agree.
        every = [{"path": f"example/orbit/{name}@{MERGE}", "sha": MERGE, "ref": "refs/pull/132/merge"}
                 for name in github.TRUSTED if name.startswith(".github/workflows/") and name != github.WORKFLOW]
        self.assertTrue(self.proved(calls=every))

    def test_a_merge_group_into_main_proves_the_tree_its_commit_tested(self):
        group = {"event": "merge_group", "head": None, "head_is_tree": True,
                 "head_branch": "gh-readonly-queue/main/pr-7-abc"}
        self.assertTrue(self.proved(**group))
        self.assertFalse(self.proved(**{**group, "head_is_tree": False}))
        self.assertFalse(self.proved(**{**group, "head_branch": "gh-readonly-queue/release/pr-7-abc"}))
        self.assertFalse(self.proved(**{**group, "head_changes": {github.WORKFLOW: "forged"}}))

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

    def test_trusted_inputs_cover_every_definition_selector_and_gate_input(self):
        for name in (".github/workflows/ci.yml", ".github/workflows/conn-gpui-checks.yml",
                     ".github/workflows/conn-server-checks.yml", ".github/workflows/conn-server-ci.yml",
                     ".github/workflows/conn-checks.yml", "tools/ci-plan", "monorepo",
                     "conn/apps/gpui/panels/bundled-panels.txt"):
            self.assertIn(name, github.TRUSTED)

    def test_proofs_from_before_a_trusted_input_existed_on_main_never_count(self):
        # main before this CI had no conn-checks.yml: nothing it proved is reused afterwards.
        self.assertFalse(self.proved(base_missing=(".github/workflows/conn-checks.yml",)))

    def test_proof_names_are_versioned_and_bound_to_the_plan(self):
        name = github.proof_name("1" * 40, "2" * 40, self.DIGEST)
        self.assertEqual(name, f"ci-tree-v2-{'1' * 40}-{'2' * 40}-{self.DIGEST}")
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
                upload.assert_called_once_with("example/orbit", checksum, None)
                self.assertEqual(checksum.read_text(), f"{digest}  {name}\n")

    def test_asset_names_accept_agent_darwin_and_reject_gateway_darwin(self):
        sha = "a" * 40
        for name, platform in [
            (f"orbit-gateway-{sha}-linux-x86_64", "linux-x86_64"),
            (f"orbit-gateway-{sha}-linux-x86_64.sha256", "linux-x86_64"),
            (f"orbit-agent-{sha}-linux-x86_64.tar.gz", "linux-x86_64"),
            (f"orbit-agent-{sha}-darwin-arm64.tar.gz", "darwin-arm64"),
            (f"orbit-agent-{sha}-darwin-arm64.tar.gz.sha256", "darwin-arm64"),
        ]:
            with self.subTest(name):
                self.assertEqual(github.ASSET.fullmatch(name)["platform"], platform)
        for name in [
            f"orbit-gateway-{sha}-darwin-arm64",
            f"orbit-gateway-{sha}-darwin-arm64.sha256",
            f"orbit-agent-{sha}-darwin-x86_64.tar.gz",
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

    def publish_directory(self, directory, sha, names):
        for name in names:
            (directory / name).write_bytes(b"bytes")
            (directory / f"{name}.sha256").write_text(f"{'c' * 64}  {name}\n")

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

    def test_darwin_publish_retry_pairs_checksum_with_the_published_binary(self):
        sha, digest = "a" * 40, "b" * 64
        linux = f"orbit-agent-{sha}-linux-x86_64.tar.gz"
        darwin = f"orbit-agent-{sha}-darwin-arm64.tar.gz"
        old = {"state": "uploaded", "digest": f"sha256:{digest}", "name": darwin}
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            self.publish_directory(directory, sha, [linux, darwin])
            with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
                  patch.object(github, "rolling_release", return_value=1),
                  patch.object(github, "assets", side_effect=[[old], []]),
                  patch.object(github.subprocess, "run"),
                  patch.object(github, "upload") as upload):
                github.publish(directory, sha, ["orbit-agent"])
            self.assertEqual((directory / f"{darwin}.sha256").read_text(), f"{digest}  {darwin}\n")
            uploaded = {call.args[1].name for call in upload.call_args_list}
            self.assertEqual(uploaded, {linux, f"{linux}.sha256", f"{darwin}.sha256"})


if __name__ == "__main__":
    unittest.main()
