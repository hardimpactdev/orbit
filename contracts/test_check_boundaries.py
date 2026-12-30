"""Unit tests for check_boundaries.py on synthetic `cargo metadata` output."""

import os
import subprocess
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_boundaries as cb  # noqa: E402

ROOT = Path("/repo")


def package(name, manifest, deps=(), source=None):
    return {
        "name": name,
        "version": "0.1.0",
        "source": source,
        "manifest_path": str(ROOT / manifest),
        "dependencies": list(deps),
    }


def path_dep(name, folder, kind=None):
    return {"name": name, "source": None, "path": str(ROOT / folder), "kind": kind}


class Boundaries(unittest.TestCase):
    def check(self, *packages):
        return cb.violations(ROOT, "x/Cargo.toml", {"packages": list(packages)})

    def test_remote_control_uses_contracts_but_cannot_import_conn(self):
        manifest = "apps/remote-control/Cargo.toml"
        self.assertIn(manifest, cb.WORKSPACES)
        deps = [path_dep("screen-transport", "contracts/screen-transport")]
        server = package("remote-control", manifest, deps)
        self.assertEqual(self.check(server), [])
        deps.append(path_dep("conn-ws", "conn/apps/server/crates/conn-ws"))
        self.assertIn("orbit reaches into conn", self.check(package("remote-control", manifest, deps))[0])

    def test_conn_may_use_contracts_and_its_own_crates(self):
        server = package(
            "conn-server",
            "conn/apps/server/crates/conn-server/Cargo.toml",
            [path_dep("orbit-target-notices", "contracts/target-notices"), path_dep("conn-ws", "conn/apps/server/crates/conn-ws")],
        )
        contract = package(
            "orbit-target-notices",
            "contracts/target-notices/Cargo.toml",
            [{"name": "serde", "source": "registry+https://github.com/rust-lang/crates.io-index"}],
        )
        self.assertEqual(self.check(server, contract), [])

    def test_the_retired_pin_is_refused(self):
        legacy = package("orbit-nats", "x", source="git+https://github.com/hardimpactdev/orbit-php?rev=47c0ccc0#47c0ccc0")
        self.assertIn("orbit-nats pin is retired", self.check(legacy)[0])

    def test_a_contract_depends_on_no_product_or_git_crate(self):
        contract = package(
            "orbit-target-notices",
            "contracts/target-notices/Cargo.toml",
            [path_dep("orbit-proto", "crates/proto"), {"name": "async-nats", "source": "git+https://github.com/nats-io/nats.rs"}],
        )
        found = self.check(contract)
        self.assertEqual(len(found), 2, found)

    def test_projects_do_not_reach_into_each_other(self):
        conn = package("conn-orbit", "conn/crates/conn-orbit/Cargo.toml", [path_dep("orbit-proto", "crates/proto")])
        orbit = package("orbit-hub", "crates/hub/Cargo.toml", [path_dep("conn-ws", "conn/apps/server/crates/conn-ws")])
        found = self.check(conn, orbit)
        self.assertEqual(len(found), 2, found)
        self.assertIn("conn reaches into orbit", found[0])
        self.assertIn("orbit reaches into conn", found[1])


    def test_contracts_share_crates_and_orbit_and_conn_both_use_them(self):
        exporter = package("orbit-hub-openapi", "contracts/hub-openapi/Cargo.toml",
                           [path_dep("orbit-hub-shared-operations", "contracts/hub-shared-operations")])
        server = package("orbit-hub", "crates/hub/Cargo.toml",
                          [path_dep("orbit-hub-shared-operations", "contracts/hub-shared-operations")])
        api = package("conn-hub-api", "conn/apps/server/crates/conn-hub-api/Cargo.toml",
                      [path_dep("orbit-hub-shared-operations", "contracts/hub-shared-operations")])
        self.assertEqual(self.check(exporter, server, api), [])

    def test_no_product_uses_the_exporter_or_its_feature(self):
        server = package("orbit-hub", "crates/hub/Cargo.toml",
                          [path_dep("orbit-hub-openapi", "contracts/hub-openapi")])
        found = self.check(server)
        self.assertEqual(len(found), 1, found)
        self.assertIn("orbit-hub-openapi is export-only", found[0])
        operations = dict(package("orbit-hub-shared-operations", "contracts/hub-shared-operations/Cargo.toml"), id="ops")
        resolve = {"nodes": [{"id": "ops", "features": ["default", "schema"]}]}
        found = cb.violations(ROOT, "Cargo.toml", {"packages": [operations], "resolve": resolve})
        self.assertEqual(found, ["Cargo.toml: orbit-hub-shared-operations resolves its export-only feature `schema`"])
        # The contracts workspace builds the exporter with it.
        self.assertEqual(cb.violations(ROOT, "contracts/Cargo.toml", {"packages": [operations], "resolve": resolve}), [])
        resolve["nodes"][0]["features"] = []
        self.assertEqual(cb.violations(ROOT, "conn/Cargo.toml", {"packages": [operations], "resolve": resolve}), [])

    def test_hub_operations_take_the_same_export_feature_rule(self):
        hub = dict(package("orbit-hub-operations", "contracts/hub-operations/Cargo.toml"), id="hub")
        resolve = {"nodes": [{"id": "hub", "features": ["schema"]}]}
        self.assertEqual(cb.violations(ROOT, "Cargo.toml", {"packages": [hub], "resolve": resolve}),
                         ["Cargo.toml: orbit-hub-operations resolves its export-only feature `schema`"])
        self.assertEqual(cb.violations(ROOT, "contracts/Cargo.toml", {"packages": [hub], "resolve": resolve}), [])

    def test_no_conn_workspace_resolves_hub_operations(self):
        hub = package("orbit-hub-operations", "contracts/hub-operations/Cargo.toml",
                      [path_dep("orbit-hub-shared-operations", "contracts/hub-shared-operations")])
        server = package("orbit-hub", "crates/hub/Cargo.toml",
                          [path_dep("orbit-hub-operations", "contracts/hub-operations")])
        self.assertEqual(self.check(hub, server), [])
        for manifest in ("conn/Cargo.toml", "conn/apps/server/Cargo.toml", "conn/apps/gpui/Cargo.toml"):
            found = cb.violations(ROOT, manifest, {"packages": [hub]})
            self.assertEqual(len(found), 1, found)
            self.assertIn("resolves orbit-hub-operations, which is Orbit's only", found[0])

    def test_shipped_binaries_forbid_non_dev_dependencies(self):
        hub_normal = package(
            "orbit-hub",
            "crates/hub/Cargo.toml",
            [path_dep("orbit-agent", "crates/agent")],
        )
        helper_build = package(
            "orbit-helper",
            "crates/helper/Cargo.toml",
            [path_dep("orbit-hub", "crates/hub", kind="build")],
        )
        agent_normal = package(
            "orbit-agent",
            "crates/agent/Cargo.toml",
            [path_dep("orbit-dns", "crates/dns")],
        )
        found = self.check(hub_normal, helper_build, agent_normal)
        self.assertEqual(len(found), 3, found)
        self.assertIn("shipped binary crate `orbit-agent` is forbidden", found[0])
        self.assertIn("shipped binary crate `orbit-hub` is forbidden", found[1])
        self.assertIn("shipped binary crate `orbit-dns` is forbidden", found[2])

    def test_shipped_binaries_allow_dev_dependencies(self):
        hub_dev = package(
            "orbit-hub",
            "crates/hub/Cargo.toml",
            [path_dep("orbit-agent", "crates/agent", kind="dev")],
        )
        self.assertEqual(self.check(hub_dev), [])

    def test_metadata_never_goes_through_the_compiler_cache(self):
        answer = subprocess.CompletedProcess([], 0, stdout='{"packages": []}', stderr="")
        with (
            mock.patch.dict(os.environ, {"RUSTC_WRAPPER": "/broken/sccache", "KEPT": "yes"}),
            mock.patch.object(cb.subprocess, "run", return_value=answer) as run,
        ):
            self.assertEqual(cb.metadata(ROOT, "x/Cargo.toml", offline=False), {"packages": []})
        env = run.call_args.kwargs["env"]
        # Empty also overrides a wrapper from a Cargo config file, which an absent variable would not.
        self.assertEqual((env["RUSTC_WRAPPER"], env["KEPT"]), ("", "yes"))


if __name__ == "__main__":
    unittest.main()
