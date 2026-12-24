#!/usr/bin/env python3
"""Unit tests for conn/apps/gpui/scripts/run-tests-parallel.py."""

import importlib.util
import os
from pathlib import Path
import sys
import threading
import time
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

    def test_live_binaries_never_overlap_and_every_target_runs_once(self):
        names = [
            ("conn-cef-host", "live_cef"),
            ("conn-cef-host", "multi_process"),
            ("conn-panel-service", "multi_process"),
            ("conn-web", "host_session"),
            ("conn-ui", "conn_ui"),
            ("conn-app", "conn_app"),
        ]
        here = Path("/repo")
        bins = [MOD.TestBinary(package, target, "test", here, here / target, 10) for package, target in names]
        self.assertEqual([b.live for b in bins], [True, True, True, True, False, False])
        lock = threading.Lock()
        running = set()
        overlaps = []
        # A rest target ends only once a live one has started, so the two groups do run side by side.
        live_started = threading.Event()

        def run_binary(_, binary):
            with lock:
                running.add(binary)
                if sum(b.live for b in running) > 1 or len(running) > workers:
                    overlaps.append(set(running))
            if binary.live:
                live_started.set()
                time.sleep(0.01)
            else:
                self.assertTrue(live_started.wait(5))
            with lock:
                running.discard(binary)
            return binary.label, 0, 0.0, ""

        for workers in (1, 4):
            live_started.clear()
            results = MOD.run_all(bins, workers, run_binary, lambda: ("doc", 0, 0.0, ""))
            self.assertEqual(sorted(r[0] for r in results), sorted([b.label for b in bins] + ["doc"]))
        self.assertEqual(overlaps, [])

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
