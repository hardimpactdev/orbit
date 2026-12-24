"""gate_names.py on this tree and on temp copies where a name the gate scripts run is renamed or removed.

No build: a copy of the two gate scripts and the files that define their names, edited in place."""

from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

import gate_names
import surfaces

ROOT = Path(__file__).resolve().parents[2]


class GateNames(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.copy = Path(directory.name)
        # The scripts and every Rust file of the crates the names resolve in, as the resolver reads them.
        for script in gate_names.SCRIPTS:
            self.place(script)
        for crate in gate_names.CRATES:
            for folder in ("src", "tests"):
                for path in (ROOT / crate / folder).rglob("*.rs"):
                    if "target" not in path.relative_to(ROOT / crate).parts:
                        self.place(path.relative_to(ROOT).as_posix())
        for path in surfaces.GATE_TEST_FILES:
            self.place(path)

    def place(self, rel):
        target = self.copy / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / rel, target)

    def edit(self, rel, old, new):
        path = self.copy / rel
        text = path.read_text()
        self.assertEqual(text.count(old), 1, (rel, old))
        path.write_text(text.replace(old, new))

    def problems(self):
        return gate_names.problems_and_files(self.copy)[0]

    def test_this_tree_defines_every_name_once_and_the_committed_list_is_current(self):
        problems, files = gate_names.problems_and_files(ROOT)
        self.assertEqual(problems, [])
        self.assertEqual(files, set(surfaces.GATE_TEST_FILES))
        want = gate_names.expected(ROOT)
        # The parser reads every form the scripts use: arrays, expect_ran, exactly_failed, the mock, anchors.
        names = set(want["names"])
        for name in ("api::gateway::tests::served_openapi_is_the_checked_in_document",
                     "api::tests::route_inventory_tests::registered_routes_export_with_admission_and_idempotency",
                     "realtime::replay::tests::replay_answers_match_the_shared_contract_fixture",
                     "conn_me_reads_the_shared_fixture",
                     "every_release_2214_operation_is_generated_or_unsupported",
                     "fleet::tests::wake_reads_the_shared_instance_wake_answers",
                     "held_session::tests::pending_accepted_completed_then_ready",
                     "conn_me_get_decodes_the_bound_contract"):
            self.assertIn(name, names)
        self.assertEqual(len(want["mocks"]), 1)
        self.assertEqual({file for file, _ in want["anchors"]},
                         {"conn/apps/server/crates/conn-gateway-api/src/held_session.rs",
                          "conn/crates/conn-orbit/src/fleet.rs", "contracts/hub-shared-operations/src/wire.rs"})
        self.assertEqual(self.problems(), [])

    def test_a_renamed_or_removed_test_fails_in_the_hub_conn_orbit_and_conn_gateway_api(self):
        cases = (
            # The Hub (Orbit's Gateway): the export test the inventory join reads.
            ("crates/gateway/src/api/tests/route_inventory_tests.rs",
             "fn registered_routes_export_with_admission_and_idempotency(",
             "fn registered_routes_exported(",
             "api::tests::route_inventory_tests::registered_routes_export_with_admission_and_idempotency"),
            ("crates/gateway/src/api/gateway.rs", "fn served_openapi_is_the_checked_in_document(",
             "fn served_openapi_matches(", "api::gateway::tests::served_openapi_is_the_checked_in_document"),
            # conn-orbit's production callers' contract tests.
            ("conn/crates/conn-orbit/src/fleet.rs", "fn wake_reads_the_shared_instance_wake_answers(",
             "fn wake_reads_shared_answers(", "fleet::tests::wake_reads_the_shared_instance_wake_answers"),
            ("conn/crates/conn-orbit/src/held_session/tests.rs", "fn pending_accepted_completed_then_ready(",
             "fn pending_then_ready(", "held_session::tests::pending_accepted_completed_then_ready"),
            # conn-gateway-api: the release 2214 fixture's test, an integration test by bare name.
            ("conn/apps/server/crates/conn-gateway-api/tests/pin.rs",
             "fn every_release_2214_operation_is_generated_or_unsupported(",
             "fn release_2214_operations(", "every_release_2214_operation_is_generated_or_unsupported"),
            # The shared definitions' fixture test.
            ("contracts/hub-shared-operations/tests/write_extension_contract.rs", "fn conn_me_reads_the_shared_fixture(",
             "fn conn_me_reads(", "conn_me_reads_the_shared_fixture"),
        )
        for rel, old, new, name in cases:
            with self.subTest(rel):
                self.setUp()
                self.assertTrue(surfaces.gateway_inventory_input(rel, ROOT), rel)
                self.edit(rel, old, new)
                problems = self.problems()
                self.assertIn(name, "\n".join(problems))
                self.assertTrue(any(p.startswith(f"{name}: ") and "defined nowhere" in p for p in problems), problems)

    def test_a_test_moved_to_another_module_or_defined_twice_fails(self):
        # Moved out of its module: the qualified name no longer resolves.
        self.edit("conn/crates/conn-orbit/src/realtime.rs", "fn grant_requests_decode_the_shared_realtime_auth_contract(",
                  "fn moved(")
        (self.copy / "conn/crates/conn-orbit/src/other.rs").write_text(
            "#[cfg(test)]\nmod tests {\n    fn grant_requests_decode_the_shared_realtime_auth_contract() {}\n}\n")
        problems = self.problems()
        self.assertTrue(any(p.startswith("realtime::tests::grant_requests_decode_the_shared_realtime_auth_contract: ")
                            for p in problems), problems)
        # A bare (integration test) name defined in two files is ambiguous.
        self.setUp()
        (self.copy / "conn/apps/server/crates/conn-gateway-api/tests/dup.rs").write_text(
            "#[test]\nfn builds_requests() {}\n")
        problems = self.problems()
        self.assertTrue(any(p.startswith("builds_requests: ") and "dup.rs" in p for p in problems), problems)

    def test_a_changed_source_anchor_or_mock_title_fails(self):
        self.edit("conn/crates/conn-orbit/src/fleet.rs",
                  "    /// Requests Orbit to wake a stopped Instance and returns the Operation UUID.\n",
                  "    /// Wakes a stopped Instance and returns the Operation UUID.\n")
        problems = self.problems()
        self.assertTrue(any(p.startswith("conn/crates/conn-orbit/src/fleet.rs: a gate script edits") for p in problems),
                        problems)
        self.setUp()
        mock = "conn/apps/ios/scripts/thread-inventory-gateway.test.mjs"
        self.edit(mock, 'test("held-session answers match the shared contract fixture (contracts/conn-session.json)"',
                  'test("held-session answers match the fixture"')
        self.assertTrue(any(p.startswith(f"{mock}: a gate script runs its test") for p in self.problems()))

    def test_the_committed_list_cannot_go_stale(self):
        # A new name in a new file: the check names the file the selector does not know.
        rel = "conn/apps/server/crates/conn-gateway-api/tests/new_contract.rs"
        (self.copy / rel).write_text("#[test]\nfn a_new_contract_test() {}\n")
        script = self.copy / "contracts/check-gateway-api.sh"
        script.write_text(script.read_text().replace("  every_release_2214_operation_is_generated_or_unsupported \\\n",
                                                     "  every_release_2214_operation_is_generated_or_unsupported \\\n"
                                                     "  a_new_contract_test \\\n", 1))
        problems = self.problems()
        self.assertIn("a_new_contract_test", "\n".join(gate_names.expected(self.copy)["names"]))
        self.assertTrue(any("GATE_TEST_FILES is stale: add " + rel in p for p in problems), problems)

    def test_the_parser_failing_to_find_names_fails(self):
        for script in gate_names.SCRIPTS:
            (self.copy / script).write_text("#!/bin/sh\n")
        self.assertTrue(any("no test names found" in p for p in self.problems()))

    def test_the_cli_exits_0_on_this_tree(self):
        run = subprocess.run([sys.executable, "-I", str(ROOT / "tools/ci-plan/gate_names.py"), "check"],
                             capture_output=True, text=True, cwd="/")
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertRegex(run.stdout, r"^gate names: \d+ test names, 1 mock test, 3 source anchors, defined in \d+ files")


if __name__ == "__main__":
    unittest.main()
