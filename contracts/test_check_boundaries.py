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


if __name__ == "__main__":
    unittest.main()
