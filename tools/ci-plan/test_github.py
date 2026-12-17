import inspect
import json
import os
import subprocess
import sys
from pathlib import Path
import tempfile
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
                    parents=None, merge_tree=None, parent_tree=None, failing=None, job_rows=None):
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
                (folder / "answers.json").write_text(json.dumps(recorded))
                fake = folder / "gh"
                fake.write_text(f"#!{sys.executable} -I\n" + inspect.cleandoc("""
                    import json, os, sys
                    answers = json.load(open(os.path.join(os.path.dirname(sys.argv[0]), "answers.json")))
                    route = sys.argv[2].removeprefix("repos/example/orbit/")
                    if route not in answers:
                        sys.exit("gh: Not Found (HTTP 404)")
                    print(json.dumps(answers[route]))
                    """) + "\n")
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
                     ".github/workflows/conn-checks.yml", "tools/ci-plan", "monorepo",
                     "conn/apps/gpui/panels/bundled-panels.txt"):
            self.assertIn(name, github.TRUSTED)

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
            payload = f"bytes:{name}".encode()
            (directory / name).write_bytes(payload)
            digest = github.hashlib.sha256(payload).hexdigest()
            (directory / f"{name}.sha256").write_text(f"{digest}  {name}\n")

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
        darwin = f"orbit-agent-{sha}-darwin-arm64.tar.gz"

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
        darwin = f"orbit-agent-{sha}-darwin-arm64.tar.gz"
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
        darwin = f"orbit-agent-{sha}-darwin-arm64.tar.gz"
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
        darwin = f"orbit-agent-{sha}-darwin-arm64.tar.gz"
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
        self.lock_bodies = []  # the exact bytes of every accepted lock upload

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
            # Real `gh api --input -` streams stdin chunked, without a Content-Length, and
            # uploads.github.com refuses it. Only a file (`--input <path>`) is accepted.
            source = args[args.index("--input") + 1] if "--input" in args else "-"
            if source == "-" or input_text is not None:
                raise subprocess.CalledProcessError(1, "gh", stderr="gh: Bad Content-Length (HTTP 400)")
            if any(row["name"] == name for row in self.rows):
                raise subprocess.CalledProcessError(1, "gh", stderr="already_exists (HTTP 422)")
            body = Path(source).read_bytes()
            self.writes.append(("lock", label))
            self.lock_bodies.append(body)
            self.add(name, body, label=label, created_at=self.now_text)
            return "{}"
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
        switches.write_text('{"builds-main": true, "static-php": false, "core-yaml-nightly": false}')
        for patcher in (patch.object(github.publishing, "FILE", switches),
                        patch.dict(os.environ, STATION_ENV),
                        patch.object(github, "rolling_release", lambda repo, sha: 7),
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

    def test_lock_body_is_the_holder_and_one_lf_read_from_a_file(self):
        release = FakeRelease()
        folder, _ = self.stage()
        self.run_publish(release, folder)
        self.assertEqual(release.lock_bodies, [b"900-1-publish\n"])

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
        off.write_text('{"builds-main": false, "static-php": false, "core-yaml-nightly": false}')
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
        release.add(github.STATION_LOCK, b"x", label="800-1-publish", created_at="2026-12-16T00:00:00Z")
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
            release.add(github.STATION_LOCK, b"x", label="800-1-prune", created_at="2026-12-16T00:00:00Z")
        with patch.object(github, "gh", release.gh), patch.object(github, "assets", release.assets):
            github.acquire_station_lock("hardimpactdev/orbit", 7, "900-1-publish",
                                        sleep=lambda s: self.fail("waited on a stale lock"),
                                        now=lambda: start + github.LOCK_STALE_SECONDS + 1)
            self.assertEqual(release.writes[0], ("delete", github.STATION_LOCK))
            # A live lock past the wait refuses, and the holder's lock stays.
            release = FakeRelease()
            release.add(github.STATION_LOCK, b"x", label="800-1-prune", created_at="2026-12-16T00:00:00Z")
        with patch.object(github, "gh", release.gh), patch.object(github, "assets", release.assets):
            with self.assertRaisesRegex(github.StationError, "held the lock"):
                github.acquire_station_lock("hardimpactdev/orbit", 7, "900-1-publish", wait=0,
                                            sleep=lambda s: None, now=lambda: start + 5)
            self.assertEqual(release.writes, [])

    def test_concurrent_publications_serialize_and_neither_is_dropped(self):
        # Two runs race: the second finds the lock, waits, then publishes its own pair.
        release = FakeRelease()
        first, _ = self.stage(b"first")
        other = "6" * 40
        release.add(github.STATION_LOCK, b"x", label="899-1-prune", created_at="2026-12-16T00:00:00Z")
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
        self.assertEqual(release.lock_bodies, [b"900-1-prune\n"])


MAIN_SHA = "7" * 40  # the final main commit
GROUP_SHA = "6" * 40  # a merge group commit GitHub recorded under another SHA
RELEASED_TREE = "a1" * 20
REPO = "hardimpactdev/orbit"


FAKE_GH_SOURCE = r'''#!/usr/bin/env python3
"""A stand-in `gh` for builds-main. State lives in the JSON file named by FAKE_GH_STATE. It models what
uploads.github.com does: a lock upload must come from a file (`--input <path>`, with a Content-Length);
`--input -` streams stdin chunked and is refused with HTTP 400."""
import hashlib
import json
import os
import sys
import time
from pathlib import Path
from urllib.parse import parse_qsl, urlsplit

STATE = Path(os.environ["FAKE_GH_STATE"])
state = json.loads(STATE.read_text())
args = sys.argv[1:]
state["calls"].append(args)


def done(code=0, message=""):
    STATE.write_text(json.dumps(state))
    if message:
        sys.stderr.write(message + "\n")
    sys.exit(code)


def add(name, body, label="", status="uploaded"):
    state["next_id"] += 1
    state["assets"].append({"id": state["next_id"], "name": name, "state": status, "label": label, "size": len(body),
                            "digest": "sha256:" + hashlib.sha256(body).hexdigest(), "body": body.hex(),
                            "created_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())})


def show(value):
    sys.stdout.write(json.dumps(value))
    done()


if args[:1] == ["api"] and "--method" not in args:
    path = args[1]
    if path.endswith("/releases/tags/builds-main"):
        show({"id": 7})
    if path.endswith("/releases/7"):
        show({"id": 7, "upload_url": "https://uploads.github.com/repos/hardimpactdev/orbit/releases/7/assets{?name,label}"})
    if path.endswith("/releases/7/assets?per_page=100") and args[2:] == ["--paginate", "--slurp"]:
        show([[{k: v for k, v in asset.items() if k != "body"} for asset in state["assets"]]])
elif args[:3] == ["api", "--method", "POST"]:
    if args[3:5] != ["-H", "Content-Type: text/plain"] or len(args) != 8 or args[6] != "--input":
        done(2, f"fake gh: unexpected POST {args}")
    url, source = args[5], args[7]
    if not url.startswith("https://uploads.github.com/repos/hardimpactdev/orbit/releases/7/assets?"):
        done(2, f"fake gh: unexpected upload URL {url}")
    query = dict(parse_qsl(urlsplit(url).query))
    post = {"input": source, "name": query["name"], "label": query["label"]}
    state["posts"].append(post)
    if source == "-":
        post["outcome"] = "400"
        done(1, "gh: Bad Content-Length (HTTP 400)")
    body = Path(source).read_bytes()
    post.update(body=body.hex(), content_length=len(body))
    if state["race_once"]:
        state["race_once"] = False
        post["outcome"] = "422"
        done(1, "already_exists (HTTP 422)")
    if any(asset["name"] == query["name"] for asset in state["assets"]):
        post["outcome"] = "422"
        done(1, "already_exists (HTTP 422)")
    if state["lock_post_error"]:
        post["outcome"] = state["lock_post_error"]
        done(1, f"gh: lock upload failed (HTTP {state['lock_post_error']})")
    add(query["name"], body, query["label"])
    post["outcome"] = "ok"
    state["events"].append(["lock", query["label"]])
    show({})
elif args[:3] == ["api", "--method", "DELETE"]:
    asset_id = int(args[3].rsplit("/", 1)[1])
    row = next((asset for asset in state["assets"] if asset["id"] == asset_id), None)
    if row is None:
        done(1, "Not Found (HTTP 404)")
    state["assets"].remove(row)
    state["events"].append(["delete", row["name"]])
    done()
elif args[:3] == ["release", "upload", "builds-main"] and args[3] == "--repo" and len(args) == 6:
    path = Path(args[5])
    if any(asset["name"] == path.name for asset in state["assets"]):
        done(1, "already_exists (HTTP 422)")
    state["events"].append(["upload", path.name])
    if path.name in state["fail_upload"]:
        add(path.name, path.read_bytes(), status="starter")
        done(1, "connection reset (HTTP 502)")
    add(path.name, path.read_bytes())
    done()
done(2, f"fake gh: unexpected call {args}")
'''


class FakeGh:
    """The fake `gh` above on a private PATH directory, with its state in a JSON file."""

    def __init__(self, root):
        self.bin = Path(root) / "fake-bin"
        self.bin.mkdir()
        (self.bin / "gh").write_text(FAKE_GH_SOURCE)
        (self.bin / "gh").chmod(0o755)
        self.state_file = Path(root) / "fake-gh-state.json"
        self.state_file.write_text(json.dumps({
            "assets": [], "next_id": 1000, "events": [], "posts": [], "calls": [], "fail_upload": [],
            "lock_post_error": None, "race_once": False}))

    def state(self):
        return json.loads(self.state_file.read_text())

    def edit(self, **changes):
        self.state_file.write_text(json.dumps({**self.state(), **changes}))

    def add(self, name, body=b"", label="", status="uploaded", age=0):
        state = self.state()
        state["next_id"] += 1
        created = github.time.strftime("%Y-%m-%dT%H:%M:%SZ", github.time.gmtime(github.time.time() - age))
        state["assets"].append({"id": state["next_id"], "name": name, "state": status, "label": label,
                                "size": len(body), "digest": "sha256:" + github.hashlib.sha256(body).hexdigest(),
                                "body": body.hex(), "created_at": created})
        self.state_file.write_text(json.dumps(state))

    def drop(self, name):
        state = self.state()
        state["assets"] = [asset for asset in state["assets"] if asset["name"] != name]
        self.state_file.write_text(json.dumps(state))

    def names(self):
        return sorted(asset["name"] for asset in self.state()["assets"])

    def asset(self, name):
        return next(asset for asset in self.state()["assets"] if asset["name"] == name)

    def environ(self):
        return {"PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}", "FAKE_GH_STATE": str(self.state_file)}


class StationLockCommandTests(unittest.TestCase):
    """The lock upload and the publisher through the real github.gh -> subprocess boundary, against a
    fake `gh` executable that refuses `--input -` as uploads.github.com does (HTTP 400)."""

    HOLDER = "900-1-publish"

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = Path(directory.name)
        self.fake = FakeGh(self.tmp)
        switches = self.tmp / "publishing.json"
        switches.write_text('{"builds-main": true, "static-php": false, "core-yaml-nightly": false}')
        for patcher in (patch.object(github.publishing, "FILE", switches),
                        patch.dict(os.environ, {**STATION_ENV, **self.fake.environ(), "HOME": str(self.tmp)}, clear=True)):
            patcher.start()
            self.addCleanup(patcher.stop)
        self.sleeps = []
        sleeper = patch.object(github.time, "sleep", self.sleep)
        sleeper.start()
        self.addCleanup(sleeper.stop)
        self.on_sleep = lambda: None

    def sleep(self, seconds):
        self.sleeps.append(seconds)
        self.on_sleep()

    def acquire(self, **options):
        return github.acquire_station_lock("hardimpactdev/orbit", 7, self.HOLDER, **options)

    def stage(self, data=b"station archive bytes"):
        folder = self.tmp / "stage"
        folder.mkdir(exist_ok=True)
        archive, sidecar = github.station_names(STATION_SHA)
        digest = github.hashlib.sha256(data).hexdigest()
        (folder / archive).write_bytes(data)
        (folder / sidecar).write_bytes(github.station_sidecar(digest, archive))
        return folder, digest

    def test_lock_is_uploaded_from_a_file_with_exactly_the_holder_and_one_lf(self):
        self.acquire()
        self.assertEqual(self.fake.names(), [github.STATION_LOCK])
        lock = self.fake.asset(github.STATION_LOCK)
        self.assertEqual(lock["label"], self.HOLDER)
        self.assertEqual(bytes.fromhex(lock["body"]), b"900-1-publish\n")
        posts = self.fake.state()["posts"]
        self.assertEqual([(p["input"] != "-", p["outcome"]) for p in posts], [(True, "ok")])  # never `--input -`
        self.assertEqual(posts[0]["content_length"], len(b"900-1-publish\n"))
        self.assertEqual((posts[0]["name"], posts[0]["label"]), (github.STATION_LOCK, self.HOLDER))
        self.assertFalse(Path(posts[0]["input"]).exists(), "the temporary lock file was left behind")
        self.assertEqual(self.sleeps, [])

    def test_the_lock_upload_names_the_text_upload_to_the_release_assets_url(self):
        self.acquire()
        call = next(c for c in self.fake.state()["calls"] if c[:3] == ["api", "--method", "POST"])
        self.assertEqual(call[3:5], ["-H", "Content-Type: text/plain"])
        self.assertTrue(call[5].startswith("https://uploads.github.com/repos/hardimpactdev/orbit/releases/7/assets?"))
        self.assertEqual(call[6], "--input")
        self.assertNotEqual(call[7], "-")

    def test_a_lost_creation_race_retries_without_waiting(self):
        self.fake.edit(race_once=True)  # another job created the lock a moment first, then released it
        self.acquire()
        posts = self.fake.state()["posts"]
        self.assertEqual([p["outcome"] for p in posts], ["422", "ok"])
        self.assertEqual(self.sleeps, [])
        self.assertEqual(self.fake.asset(github.STATION_LOCK)["label"], self.HOLDER)
        self.assertFalse(any(Path(p["input"]).exists() for p in posts))

    def test_a_live_lock_of_another_run_is_waited_for_then_taken(self):
        self.fake.add(github.STATION_LOCK, b"700-2-prune\n", label="700-2-prune")
        self.on_sleep = lambda: self.fake.drop(github.STATION_LOCK)  # the other run releases it
        self.acquire()
        self.assertEqual(self.sleeps, [github.LOCK_POLL_SECONDS])
        lock = self.fake.asset(github.STATION_LOCK)
        self.assertEqual((lock["label"], bytes.fromhex(lock["body"])), (self.HOLDER, b"900-1-publish\n"))
        self.assertEqual(self.fake.state()["events"], [["lock", self.HOLDER]])

    def test_a_live_foreign_lock_times_out_and_is_left_untouched(self):
        self.fake.add(github.STATION_LOCK, b"700-2-prune\n", label="700-2-prune")
        with self.assertRaisesRegex(github.StationError, "held the lock"):
            self.acquire(wait=0)
        state = self.fake.state()
        self.assertEqual(state["posts"], [])
        self.assertEqual(state["events"], [])
        self.assertEqual(self.fake.asset(github.STATION_LOCK)["label"], "700-2-prune")
        self.assertEqual(self.sleeps, [])

    def test_a_genuine_upload_error_is_raised_and_not_retried(self):
        for code in ("500", "403"):
            with self.subTest(code):
                self.fake.edit(lock_post_error=code, posts=[], events=[])
                with self.assertRaises(subprocess.CalledProcessError) as caught:
                    self.acquire()
                self.assertIn(f"(HTTP {code})", caught.exception.stderr)
                self.assertEqual([p["outcome"] for p in self.fake.state()["posts"]], [code])
                self.assertEqual(self.sleeps, [])
                self.assertEqual(self.fake.names(), [])

    def test_a_stale_lock_and_our_own_leftover_are_deleted_then_the_lock_is_taken(self):
        for label, age in (("700-2-prune", github.LOCK_STALE_SECONDS + 600), (self.HOLDER, 0)):
            with self.subTest(label):
                self.fake.edit(assets=[], events=[], posts=[])
                self.fake.add(github.STATION_LOCK, f"{label}\n".encode(), label=label, age=age)
                self.acquire()
                self.assertEqual(self.fake.state()["events"], [["delete", github.STATION_LOCK], ["lock", self.HOLDER]])
                self.assertEqual(self.fake.asset(github.STATION_LOCK)["label"], self.HOLDER)
                self.assertEqual(self.sleeps, [])

    def test_publish_takes_the_lock_first_uploads_the_pair_and_releases_the_lock(self):
        folder, digest = self.stage()
        archive, sidecar = github.station_names(STATION_SHA)
        self.assertEqual(github.station_publish(folder, STATION_SHA, expected=digest), digest)
        self.assertEqual(self.fake.state()["events"], [
            ["lock", self.HOLDER], ["upload", archive], ["upload", sidecar], ["delete", github.STATION_LOCK]])
        self.assertEqual(self.fake.names(), sorted([archive, sidecar]))
        self.assertEqual(bytes.fromhex(self.fake.asset(sidecar)["body"]), github.station_sidecar(digest, archive))
        self.assertEqual([p["outcome"] for p in self.fake.state()["posts"]], ["ok"])

    def test_publish_releases_the_lock_when_an_upload_fails(self):
        folder, _ = self.stage()
        archive, sidecar = github.station_names(STATION_SHA)
        self.fake.edit(fail_upload=[sidecar])
        with self.assertRaises(subprocess.CalledProcessError):
            github.station_publish(folder, STATION_SHA)
        events = self.fake.state()["events"]
        self.assertEqual(events[0], ["lock", self.HOLDER])
        self.assertEqual(events[-1], ["delete", github.STATION_LOCK])
        self.assertNotIn(github.STATION_LOCK, self.fake.names())

    def test_publish_stops_when_the_lock_cannot_be_created(self):
        folder, _ = self.stage()
        self.fake.edit(lock_post_error="500")
        with self.assertRaises(subprocess.CalledProcessError):
            github.station_publish(folder, STATION_SHA)
        self.assertEqual(self.fake.state()["events"], [])
        self.assertEqual(self.fake.names(), [])


class FakeQueue:
    """ci.yml's runs as GitHub's Actions API answers them for one released main commit: merge-group
    runs (a busy queue's included), the commits and trees they tested, and the main push runs."""

    def __init__(self, test):
        self.test = test
        self.commits = {MAIN_SHA: {"tree": {"sha": RELEASED_TREE}, "committer": {"date": "2026-12-16T20:00:00Z"}}}
        self.groups = []  # (run, recorded attempt, jobs)
        self.mains = []
        self.listed = []

    def commit(self, sha, tree):
        self.commits[sha] = {"tree": {"sha": tree}, "committer": {"date": "2026-12-16T19:00:00Z"}}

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
        if route == f"actions/workflows/ci.yml/runs?head_sha={MAIN_SHA}&event=merge_group&per_page=100":
            return [{"workflow_runs": [run for run, _, _ in self.groups if run["head_sha"] == MAIN_SHA]}]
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
    def passing(*, station="success", required="success", verdict="success", graphs="success"):
        rows = [{"name": "Plan and format", "conclusion": "success"},
                {"name": github.VERDICT, "conclusion": verdict},
                {"name": github.CHECK, "conclusion": required}]
        for name, state in zip(github.STATION_CHECKS, (station, graphs)):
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

    # ---- the exact main SHA -----------------------------------------------------------------------

    def test_a_pending_main_push_run_is_waited_for_not_lost(self):
        queue = FakeQueue(self)
        queue.group(501, MAIN_SHA)
        pending = FakeQueue(self)
        pending.main(status="in_progress", conclusion=None)
        done = FakeQueue(self)
        done.main()
        result, polls = self.check(queue, wait=3600, clock=[0], answers=[[], pending.mains, pending.mains, done.mains])
        self.assertEqual(result["main"], {"run_id": 900, "run_attempt": 1})
        self.assertEqual(polls, [github.CHECKS_POLL_SECONDS] * 3)
        with self.assertRaisesRegex(github.StationError, "has not completed"):
            self.check(queue, wait=120, clock=[0], answers=[pending.mains])

    def test_the_final_sha_run_must_be_a_complete_success(self):
        def mains(*runs):
            fake = FakeQueue(self)
            for options in runs:
                fake.main(**options)
            return fake.mains

        cases = {
            "failed run": mains({"conclusion": "failure"}),
            "cancelled run": mains({"conclusion": "cancelled"}),
            "required checks skipped": mains({"jobs": [{"name": github.VERDICT, "conclusion": "success"},
                                                       {"name": github.CHECK, "conclusion": "skipped"}]}),
            "verdict failed": mains({"jobs": [{"name": github.VERDICT, "conclusion": "failure"},
                                              {"name": github.CHECK, "conclusion": "success"}]}),
            "newer run failed": mains({}, {"run_id": 901, "conclusion": "failure"}),
            "latest attempt failed": mains({"attempt": 2, "jobs": [{"name": github.VERDICT, "conclusion": "success"},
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
        self.assertIn("trusted = {path: object_at(base_tree, path, entries) for path in TRUSTED}", source)
        self.assertIn("tested_for_main(run, tree, base_tree, repo, trusted)", source)
        self.assertNotIn("station", inspect.getsource(github.proved).lower())


if __name__ == "__main__":
    unittest.main()
