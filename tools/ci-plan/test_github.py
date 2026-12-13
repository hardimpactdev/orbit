import os
import sys
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import github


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
                    conclusion="success", base_ref="main", pr_head=None, merge_tree=None,
                    head_changes=None, base_missing=(), head_branch=None, pulls=True,
                    head_is_tree=False, artifact_digest=None):
        """A repository whose main tree is `base_tree`, and one CI run with one tree proof artifact."""
        tree, base_tree = "1" * 40, "2" * 40
        # A merge group's commit is the tree it tested; a pull request's head is not.
        head_tree = tree if head_is_tree else "head-tree"
        main = {name: f"main:{name}" for name in github.TRUSTED}
        base_objects = {name: oid for name, oid in main.items() if name not in base_missing}
        head_objects = {**main, **(head_changes or {})}
        trees = {**self.trees_for(base_tree, base_objects), **self.trees_for(head_tree, head_objects)}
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

        name = github.proof_name(tree, base_tree, self.DIGEST)
        uploaded = github.proof_name(tree, base_tree, artifact_digest or self.DIGEST)
        artifact = {"expired": False, "name": uploaded, "workflow_run": {"id": 42}}
        jobs = {"jobs": [{"name": github.CHECK, "conclusion": conclusion}]}

        def pages(route):
            if route.startswith("actions/artifacts?"):
                self.assertIn(f"name={name}", route)
                # GitHub filters by exact name; a proof of another plan is not returned.
                return [{"artifacts": [artifact] if uploaded == name else []}]
            self.assertIn("/attempts/2/jobs", route)
            return [jobs]

        return tree, base_tree, api, pages

    def proved(self, **github_state):
        tree, base_tree, api, pages = self.fake_github(**github_state)
        with (patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/orbit"}),
              patch.object(github, "api", side_effect=api),
              patch.object(github, "pages", side_effect=pages)):
            return github.proved(tree, base_tree, self.DIGEST)

    def test_a_main_pull_request_run_of_mains_ci_proves_the_tree(self):
        self.assertTrue(self.proved())

    def test_a_merge_group_into_main_proves_the_tree_its_commit_tested(self):
        group = {"event": "merge_group", "head": None, "pulls": False, "head_is_tree": True,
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
            ("pull request into another branch", {"base_ref": "release"}),
            ("run of an older head", {"pr_head": "newer-sha"}),
            ("merge commit of another tree", {"merge_tree": "3" * 40}),
            ("run without a pull request", {"pulls": False}),
            ("proof of another plan (incomplete)", {"artifact_digest": "fedcba9876543210"}),
        ]:
            with self.subTest(label):
                self.assertFalse(self.proved(**state))

    def test_a_run_that_changed_any_trusted_input_does_not_prove_the_tree(self):
        for name in github.TRUSTED:
            with self.subTest(name):
                self.assertFalse(self.proved(head_changes={name: "forged"}))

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
