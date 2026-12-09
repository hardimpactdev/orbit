import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import github


class GitHubTests(unittest.TestCase):
    def test_only_the_matching_pr_or_merge_group_required_check_proves_the_tree(self):
        tree, base_tree = "1" * 40, "2" * 40
        name = github.proof_name(tree, base_tree)
        artifact = {"expired": False, "name": name, "workflow_run": {"id": 42}}
        repo = "example/orbit"
        for event, head, path, conclusion, expected in [
            ("pull_request", repo, github.WORKFLOW, "success", True),
            ("pull_request", "fork/orbit", github.WORKFLOW, "success", False),
            ("pull_request", None, github.WORKFLOW, "success", False),
            ("merge_group", None, github.WORKFLOW, "success", True),
            ("push", repo, github.WORKFLOW, "success", False),
            ("pull_request", repo, ".github/workflows/other.yml", "success", False),
            ("pull_request", repo, github.WORKFLOW, "cancelled", False),
        ]:
            with self.subTest(event=event, head=head, path=path, conclusion=conclusion):
                run = {"event": event, "path": path, "run_attempt": 2,
                       "head_repository": {"full_name": head} if head else None}
                jobs = {"jobs": [{"name": github.CHECK, "conclusion": conclusion}]}
                with (patch.dict(os.environ, {"GITHUB_REPOSITORY": repo}),
                      patch.object(github, "api", return_value=run),
                      patch.object(github, "pages", side_effect=[[{"artifacts": [artifact]}], [jobs]]) as pages):
                    self.assertEqual(github.proved(tree, base_tree), expected)
                    self.assertIn(f"name={name}", pages.call_args_list[0].args[0])
                    if pages.call_count == 2:
                        self.assertIn("/attempts/2/jobs", pages.call_args_list[1].args[0])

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
