"""Unit tests for check_boundaries.py on synthetic `cargo metadata` output."""

import sys
import unittest
from pathlib import Path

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


def path_dep(name, folder):
    return {"name": name, "source": None, "path": str(ROOT / folder)}


class Boundaries(unittest.TestCase):
    def check(self, *packages):
        return cb.violations(ROOT, "x/Cargo.toml", {"packages": list(packages)})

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
        orbit = package("orbit-gateway", "crates/gateway/Cargo.toml", [path_dep("conn-ws", "conn/apps/server/crates/conn-ws")])
        found = self.check(conn, orbit)
        self.assertEqual(len(found), 2, found)
        self.assertIn("conn reaches into orbit", found[0])
        self.assertIn("orbit reaches into conn", found[1])


    def test_contracts_share_crates_and_orbit_and_conn_both_use_them(self):
        exporter = package("orbit-gateway-openapi", "contracts/gateway-openapi/Cargo.toml",
                           [path_dep("orbit-gateway-operations", "contracts/gateway-operations")])
        gateway = package("orbit-gateway", "crates/gateway/Cargo.toml",
                          [path_dep("orbit-gateway-operations", "contracts/gateway-operations")])
        api = package("conn-gateway-api", "conn/apps/server/crates/conn-gateway-api/Cargo.toml",
                      [path_dep("orbit-gateway-operations", "contracts/gateway-operations")])
        self.assertEqual(self.check(exporter, gateway, api), [])

    def test_no_product_uses_the_exporter_or_its_feature(self):
        gateway = package("orbit-gateway", "crates/gateway/Cargo.toml",
                          [path_dep("orbit-gateway-openapi", "contracts/gateway-openapi")])
        found = self.check(gateway)
        self.assertEqual(len(found), 1, found)
        self.assertIn("orbit-gateway-openapi is export-only", found[0])
        operations = dict(package("orbit-gateway-operations", "contracts/gateway-operations/Cargo.toml"), id="ops")
        resolve = {"nodes": [{"id": "ops", "features": ["default", "schema"]}]}
        found = cb.violations(ROOT, "Cargo.toml", {"packages": [operations], "resolve": resolve})
        self.assertEqual(found, ["Cargo.toml: orbit-gateway-operations resolves its export-only feature `schema`"])
        # The contracts workspace builds the exporter with it.
        self.assertEqual(cb.violations(ROOT, "contracts/Cargo.toml", {"packages": [operations], "resolve": resolve}), [])
        resolve["nodes"][0]["features"] = []
        self.assertEqual(cb.violations(ROOT, "conn/Cargo.toml", {"packages": [operations], "resolve": resolve}), [])

    def test_shipped_orbit_binaries_stay_decoupled_in_non_dev_dependencies(self):
        # Dev-dependencies (e.g. Gateway tests exercising orbit-agent helpers) are allowed.
        dev_dep = {**path_dep("orbit-agent", "crates/agent"), "kind": "dev"}
        gateway_dev = package("orbit-gateway", "crates/gateway/Cargo.toml", [dev_dep])
        agent = package("orbit-agent", "crates/agent/Cargo.toml")
        self.assertEqual(cb.violations(ROOT, "Cargo.toml", {"packages": [gateway_dev, agent]}), [])

        # Direct non-dev dependency between shipped binaries is refused.
        gateway_direct = package(
            "orbit-gateway",
            "crates/gateway/Cargo.toml",
            [path_dep("orbit-agent", "crates/agent")],
        )
        found = cb.violations(ROOT, "Cargo.toml", {"packages": [gateway_direct, agent]})
        self.assertEqual(len(found), 1, found)
        self.assertIn("orbit-gateway depends on shipped binary crate orbit-agent", found[0])

        # Transitive non-dev dependency through a helper crate is also refused.
        gateway_via_helper = package(
            "orbit-gateway",
            "crates/gateway/Cargo.toml",
            [path_dep("orbit-helper", "crates/helper")],
        )
        helper = package(
            "orbit-helper",
            "crates/helper/Cargo.toml",
            [path_dep("orbit-agent", "crates/agent")],
        )
        found = cb.violations(ROOT, "Cargo.toml", {"packages": [gateway_via_helper, helper, agent]})
        self.assertEqual(len(found), 1, found)
        self.assertIn("orbit-gateway depends on shipped binary crate orbit-agent", found[0])


if __name__ == "__main__":
    unittest.main()
