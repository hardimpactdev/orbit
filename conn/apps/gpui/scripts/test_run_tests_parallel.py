#!/usr/bin/env python3
"""Unit tests for conn/apps/gpui/scripts/run-tests-parallel.py."""

import importlib.util
import os
from pathlib import Path
import sys
import unittest
from unittest import mock


SCRIPTS_DIR = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("run_tests_parallel", SCRIPTS_DIR / "run-tests-parallel.py")
assert SPEC is not None and SPEC.loader is not None
MOD = importlib.util.module_from_spec(SPEC)
sys.modules["run_tests_parallel"] = MOD
SPEC.loader.exec_module(MOD)


class RunTestsParallelTests(unittest.TestCase):
    def test_parse_test_binaries_filters_dedups_and_orders_heavy_first(self):
        lines = [
            "not json at all",
            '{"reason":"build-finished","success":true}',
            '{"reason":"compiler-artifact","package_id":"path+file:///repo/crates/conn-app#0.1.0","manifest_path":"/repo/crates/conn-app/Cargo.toml","target":{"kind":["bin"],"name":"conn-app"},"profile":{"test":false},"executable":"/t/debug/conn-app"}',
            '{"reason":"compiler-artifact","package_id":"path+file:///repo/crates/conn-ui#0.1.0","manifest_path":"/repo/crates/conn-ui/Cargo.toml","target":{"kind":["lib"],"name":"conn_ui"},"profile":{"test":true},"executable":"/t/debug/deps/conn_ui-111"}',
            '{"reason":"compiler-artifact","package_id":"path+file:///repo/crates/conn-app#0.1.0","manifest_path":"/repo/crates/conn-app/Cargo.toml","target":{"kind":["bin"],"name":"conn_app"},"profile":{"test":true},"executable":"/t/debug/deps/conn_app-222"}',
            '{"reason":"compiler-artifact","package_id":"path+file:///repo/crates/conn-cef-host#0.1.0","manifest_path":"/repo/crates/conn-cef-host/Cargo.toml","target":{"kind":["test"],"name":"live_cef"},"profile":{"test":true},"executable":"/t/debug/deps/live_cef-333"}',
            '{"reason":"compiler-artifact","package_id":"path+file:///repo/crates/conn-panel-service#0.1.0","manifest_path":"/repo/crates/conn-panel-service/Cargo.toml","target":{"kind":["test"],"name":"multi_process"},"profile":{"test":true},"executable":"/t/debug/deps/multi_process-444"}',
            # Duplicate executable must be deduplicated.
            '{"reason":"compiler-artifact","package_id":"path+file:///repo/crates/conn-panel-service#0.1.0","manifest_path":"/repo/crates/conn-panel-service/Cargo.toml","target":{"kind":["test"],"name":"multi_process"},"profile":{"test":true},"executable":"/t/debug/deps/multi_process-444"}',
            # Package name via @version suffix when folder name differs.
            '{"reason":"compiler-artifact","package_id":"path+file:///repo/crates/web-dir#conn-web@0.1.0","manifest_path":"/repo/crates/web-dir/Cargo.toml","target":{"kind":["test"],"name":"host_session"},"profile":{"test":true},"executable":"/t/debug/deps/host_session-555"}',
        ]
        bins = MOD.parse_test_binaries(lines)
        self.assertEqual(
            [(b.package, b.target, b.kind, b.priority) for b in bins],
            [
                ("conn-cef-host", "live_cef", "test", 0),
                ("conn-panel-service", "multi_process", "test", 0),
                ("conn-app", "conn_app", "bin", 1),
                ("conn-web", "host_session", "test", 2),
                ("conn-ui", "conn_ui", "lib", 10),
            ],
        )

    def test_default_workers_respects_env_and_cpu_bounds(self):
        with mock.patch.dict(os.environ, {"CONN_GPUI_TEST_WORKERS": "6"}):
            self.assertEqual(MOD.default_workers(), 6)
        with mock.patch.dict(os.environ, {"CONN_GPUI_TEST_WORKERS": ""}):
            with mock.patch.object(os, "cpu_count", return_value=24):
                self.assertEqual(MOD.default_workers(), 4)
            with mock.patch.object(os, "cpu_count", return_value=3):
                self.assertEqual(MOD.default_workers(), 2)


if __name__ == "__main__":
    unittest.main()
