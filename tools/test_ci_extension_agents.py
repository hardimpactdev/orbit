"""The Rust agent job builds, lints and tests every Gateway extension's agent crate, such as ai-router's.

The extension crates live under apps/gateway/extensions/*/agent and compose into the agent as path dependencies.
`cargo clippy --workspace` lints only workspace members, never a path dependency outside the workspace, so each
extension crate must be a member of the apps/agent workspace.
"""
from pathlib import Path
import re
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
AGENT = ROOT / 'apps/agent'
WORKFLOW = ROOT / '.github/workflows/ci.yml'


def extension_crates():
    return sorted(path.parent for path in ROOT.glob('apps/gateway/extensions/*/agent/Cargo.toml'))


def manifest(directory):
    return tomllib.loads((directory / 'Cargo.toml').read_text())


class ExtensionAgentCratesTest(unittest.TestCase):
    def test_the_ai_router_crate_is_found(self):
        self.assertIn(ROOT / 'apps/gateway/extensions/ai-router/agent', extension_crates())

    def test_each_extension_crate_is_a_member_of_the_agent_workspace(self):
        members = {(AGENT / member).resolve() for member in manifest(AGENT)['workspace']['members']}
        for crate in extension_crates():
            with self.subTest(crate=crate.relative_to(ROOT)):
                self.assertIn(crate.resolve(), members, 'cargo clippy --workspace does not lint a crate outside the workspace')
                workspace = manifest(crate)['package'].get('workspace')
                self.assertIsNotNone(workspace, 'the crate must name apps/agent as its workspace')
                self.assertEqual(AGENT.resolve(), (crate / workspace).resolve())

    def test_each_extension_crate_is_a_path_dependency_of_the_agent(self):
        paths = {(AGENT / spec['path']).resolve() for spec in manifest(AGENT)['dependencies'].values()
                 if isinstance(spec, dict) and 'path' in spec}
        for crate in extension_crates():
            with self.subTest(crate=crate.relative_to(ROOT)):
                self.assertIn(crate.resolve(), paths, 'scripts/check-crates tests the agent and its path dependencies')

    def test_the_agent_job_lints_the_workspace_and_tests_its_composed_crates(self):
        workflow = WORKFLOW.read_text()
        self.assertRegex(workflow, re.compile(r'^\s+run: cargo clippy --locked --workspace --all-targets -- -D warnings$', re.M))
        self.assertRegex(workflow, re.compile(r'^\s+run: scripts/check-crates test --locked$', re.M))


if __name__ == '__main__':
    unittest.main()
