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
        for event, path, conclusion, expected in [
            ("pull_request", github.WORKFLOW, "success", True),
            ("merge_group", github.WORKFLOW, "success", True),
            ("push", github.WORKFLOW, "success", False),
            ("pull_request", ".github/workflows/other.yml", "success", False),
            ("pull_request", github.WORKFLOW, "cancelled", False),
        ]:
            with self.subTest(event=event, path=path, conclusion=conclusion):
                run = {"event": event, "path": path, "run_attempt": 2}
                jobs = {"jobs": [{"name": github.CHECK, "conclusion": conclusion}]}
                with (patch.object(github, "api", return_value=run),
                      patch.object(github, "pages", side_effect=[[{"artifacts": [artifact]}], [jobs]]) as pages):
                    self.assertEqual(github.proved(tree, base_tree), expected)
                    self.assertIn(f"name={name}", pages.call_args_list[0].args[0])
                    if pages.call_count == 2:
                        self.assertIn("/attempts/2/jobs", pages.call_args_list[1].args[0])

    def test_retention_counts_commit_sets_with_complete_pairs(self):
        def row(name, created, state="uploaded"):
            return {"name": name, "state": state, "created_at": created}

        first = "orbit-gateway-" + "a" * 40 + "-linux-x86_64"
        second = "orbit-agent-" + "b" * 40 + "-linux-x86_64.tar.gz"
        partial = "orbit-gateway-" + "c" * 40 + "-linux-x86_64"
        rows = [row(first, "2026-12-01"), row(second, "2026-12-02"),
                row(f"{first}.sha256", "2026-12-01"), row(f"{second}.sha256", "2026-12-02"),
                row(partial, "2026-12-03"), row(f"{partial}.sha256", "2026-12-03", "starter")]
        self.assertEqual([[asset["name"] for asset in group] for group in github.recent_builds(rows)],
                         [[second, f"{second}.sha256"], [first, f"{first}.sha256"]])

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
