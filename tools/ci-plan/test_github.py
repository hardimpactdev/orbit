import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import github


class GitHubTests(unittest.TestCase):
    def fake_github(self, *, event="pull_request", head="example/orbit", path=github.WORKFLOW,
                    conclusion="success", base_ref="main", pr_head=None, merge_tree=None,
                    head_ci="ci-main", head_plan="plan-main", head_branch=None, pulls=True,
                    head_is_tree=False):
        """A repository whose main tree is `base_tree`, and one CI run with one tree proof artifact."""
        tree, base_tree = "1" * 40, "2" * 40
        # A merge group's commit is the tree it tested; a pull request's head is not.
        head_tree = tree if head_is_tree else "head-tree"
        trees = {
            # tree -> {name: object}
            base_tree: {".github": "gh-base", "tools": "tools-base"},
            "gh-base": {"workflows": "wf-base"}, "wf-base": {"ci.yml": "ci-main"},
            "tools-base": {"ci-plan": "plan-main"},
            head_tree: {".github": "gh-head", "tools": "tools-head"},
            "gh-head": {"workflows": "wf-head"}, "wf-head": {"ci.yml": head_ci},
            "tools-head": {"ci-plan": head_plan},
        }
        commits = {"head-sha": head_tree, "merge-sha": merge_tree or tree}
        run = {"event": event, "path": path, "run_attempt": 2, "head_sha": "head-sha",
               "head_branch": head_branch, "head_repository": {"full_name": head} if head else None,
               "pull_requests": [{"number": 7}] if pulls else []}
        pull = {"base": {"ref": base_ref, "repo": {"full_name": "example/orbit"}},
                "head": {"sha": pr_head or "head-sha"}, "merge_commit_sha": "merge-sha"}

        def api(route, *args):
            if route == "actions/runs/42":
                return run
            if route == "pulls/7":
                return pull
            if route.startswith("git/commits/"):
                return {"tree": {"sha": commits[route.removeprefix("git/commits/")]}}
            if route.startswith("git/trees/"):
                entries = trees[route.removeprefix("git/trees/")]
                return {"tree": [{"path": name, "sha": sha} for name, sha in entries.items()]}
            raise AssertionError(route)

        name = github.proof_name(tree, base_tree)
        artifact = {"expired": False, "name": name, "workflow_run": {"id": 42}}
        jobs = {"jobs": [{"name": github.CHECK, "conclusion": conclusion}]}

        def pages(route):
            if route.startswith("actions/artifacts?"):
                self.assertIn(f"name={name}", route)
                return [{"artifacts": [artifact]}]
            self.assertIn("/attempts/2/jobs", route)
            return [jobs]

        return tree, base_tree, api, pages

    def proved(self, **github_state):
        tree, base_tree, api, pages = self.fake_github(**github_state)
        with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
              patch.object(github, "api", side_effect=api),
              patch.object(github, "pages", side_effect=pages)):
            return github.proved(tree, base_tree)

    def test_a_main_pull_request_run_of_mains_ci_proves_the_tree(self):
        self.assertTrue(self.proved())

    def test_a_merge_group_into_main_proves_the_tree_its_commit_tested(self):
        group = {"event": "merge_group", "head": None, "pulls": False, "head_is_tree": True,
                 "head_branch": "gh-readonly-queue/main/pr-7-abc"}
        self.assertTrue(self.proved(**group))
        self.assertFalse(self.proved(**{**group, "head_is_tree": False}))
        self.assertFalse(self.proved(**{**group, "head_branch": "gh-readonly-queue/release/pr-7-abc"}))
        self.assertFalse(self.proved(**{**group, "head_ci": "ci-forged"}))

    def test_a_forged_or_foreign_proof_does_not_prove_the_tree(self):
        for label, state in [
            ("fork pull request", {"head": "fork/orbit"}),
            ("no head repository", {"head": None}),
            ("push run", {"event": "push"}),
            ("another workflow", {"path": ".github/workflows/other.yml"}),
            ("failed Required checks", {"conclusion": "cancelled"}),
            ("pull request into another branch", {"base_ref": "release"}),
            ("run of an older head", {"pr_head": "newer-sha"}),
            ("merge commit of another tree", {"merge_tree": "3" * 40}),
            ("run without a pull request", {"pulls": False}),
            ("pull request that changes ci.yml", {"head_ci": "ci-forged"}),
            ("pull request that changes tools/ci-plan", {"head_plan": "plan-forged"}),
        ]:
            with self.subTest(label):
                self.assertFalse(self.proved(**state))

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


if __name__ == "__main__":
    unittest.main()
