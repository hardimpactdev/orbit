#!/usr/bin/env python3
"""Unit tests for conn/apps/gpui/scripts/run-tests-parallel.py."""

import contextlib
import importlib.util
import io
import os
from pathlib import Path
import sys
import tempfile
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


def cargo_output(*tests, message="assertion `left == right` failed", noise=0):
    """What a libtest binary prints when `tests` fail, each with a backtrace of `noise` frames."""
    out = "".join(f"test {name} ... FAILED\n" for name in tests) + "test fine ... ok\n\nfailures:\n\n"
    for name in tests:
        out += (
            f"---- {name} stdout ----\n\nthread '{name}' (77) panicked at src/{name.split('::')[0]}.rs:10:5:\n"
            f"{message}\n  left: 1\n right: 2\nstack backtrace:\n"
        )
        out += "".join(f"  {i}: frame_{i}\n" for i in range(noise)) + "\n"
    names = "".join(f"    {name}\n" for name in tests)
    return f"{out}\nfailures:\n{names}\ntest result: FAILED. 1 passed; {len(tests)} failed\n"


def logged_bytes(text):
    return sum(len(line.encode()) + 1 + MOD.TIMESTAMP_BYTES for line in text.split("\n"))


class FailureRecapTests(unittest.TestCase):
    def test_every_failed_target_shows_its_test_and_assertion_without_the_backtrace(self):
        recap = MOD.failure_recap([
            ("conn-app (bin)", 101, cargo_output("vm::opens", noise=500)),
            ("conn-ui (lib)", 101, cargo_output("tree::folds", "tree::unfolds")),
            ("conn-web :: ipc (test)", 101, "---- worker stdout ----\n\nthread 'tokio-rt' panicked at src/w.rs:1:2:\nboom\n"),
            ("conn-cli :: args (test)", 101, "---- parses stdout ----\nError: \"no such flag\"\n\nfailures:\n    parses\n"),
            ("conn-cef-host :: live_cef (test)", -6, "starting\nhost did not exit\n"),
        ], 9.0)
        self.assertEqual(recap.split("\n"), [
            "==> failure recap (full output above)",
            "FAILED conn-app (bin) (exit 101)",
            "  thread 'vm::opens' (77) panicked at src/vm.rs:10:5:",
            "  assertion `left == right` failed",
            "    left: 1",
            "   right: 2",
            "FAILED conn-ui (lib) (exit 101)",
            "  thread 'tree::folds' (77) panicked at src/tree.rs:10:5:",
            "  assertion `left == right` failed",
            "    left: 1",
            "   right: 2",
            "  thread 'tree::unfolds' (77) panicked at src/tree.rs:10:5:",
            "  assertion `left == right` failed",
            "    left: 1",
            "   right: 2",
            "FAILED conn-web :: ipc (test) (exit 101)",
            "  ---- worker stdout ----",
            "  thread 'tokio-rt' panicked at src/w.rs:1:2:",
            "  boom",
            "FAILED conn-cli :: args (test) (exit 101)",
            "  ---- parses stdout ----",
            '  Error: "no such flag"',
            "FAILED conn-cef-host :: live_cef (test) (exit -6)",
            "  starting",
            "  host did not exit",
            "==> 5 test target(s) failed in 9.0s: conn-app (bin), conn-ui (lib), conn-web :: ipc (test), "
            "conn-cli :: args (test), conn-cef-host :: live_cef (test)",
        ])

    def test_the_recap_is_bounded_and_still_names_what_does_not_fit(self):
        many = [f"suite::größe_{i}" for i in range(40)]
        out = cargo_output(*many, message="assertion failed: " + "détail " * 400)
        for targets in (1, 3, 8):
            recap = MOD.failure_recap([(f"crate-{i} (lib)", 101, out) for i in range(targets)], 9.0)
            self.assertLessEqual(logged_bytes(recap), MOD.RECAP_BYTES)
            for line in recap.split("\n"):
                self.assertLessEqual(len(line.encode()), MOD.RECAP_LINE_BYTES)
            for section in recap.split("FAILED crate-")[1:]:
                self.assertIn("panicked at src/suite.rs:10:5:", section)
                self.assertIn("not shown in full (", section)

    def test_many_failed_targets_stay_within_the_bound(self):
        crash = "dyld: Library not loaded: @rpath/libsynthetic.dylib\n  Referenced from: test binary\n"
        for targets in (9, 20, 80, 400):
            failed = [(f"conn-crate-{i} :: multi_process (test)", -6, crash) for i in range(targets)]
            recap = MOD.failure_recap(failed, 123.4)
            self.assertLessEqual(logged_bytes(recap), MOD.RECAP_BYTES)
            lines = recap.split("\n")
            self.assertEqual(lines[1:4], [
                "FAILED conn-crate-0 :: multi_process (test) (exit -6)",
                "  dyld: Library not loaded: @rpath/libsynthetic.dylib",
                "    Referenced from: test binary",
            ])
            shown = recap.count("\nFAILED ")
            self.assertGreaterEqual(shown, 8)
            if targets > 9:
                self.assertTrue(lines[-2].startswith(
                    f"also FAILED ({targets - shown}): conn-crate-{shown} :: multi_process (test), "
                ))
            self.assertTrue(lines[-1].startswith(f"==> {targets} test target(s) failed in 123.4s: conn-crate-0 ::"))
            self.assertTrue(lines[-1].endswith(" more"))
        # Long labels and long failures together keep to the bound too.
        failed = [("c" * 230 + str(i), 101, cargo_output(*(f"t::{n}" for n in range(9)))) for i in range(80)]
        self.assertLessEqual(logged_bytes(MOD.failure_recap(failed, 1.0)), MOD.RECAP_BYTES)

    def test_a_shortened_quoted_credential_cannot_expose_the_next_one(self):
        # crates/hub-projects/src/github/actions/tests.rs reads this same output and recap as the Hub does.
        long = 'TOKEN="' + "synthetic words " * 40 + '"'
        out = (
            "---- config::matches stdout ----\n\nthread 'config::matches' panicked at src/config.rs:1:2:\n"
            f'assertion failed: {long}\nTOKEN="synthetic_second"\n'
        )
        self.assertEqual(MOD.failure_recap([("conn-app (bin)", 101, out)], 9.0).split("\n"), [
            "==> failure recap (full output above)",
            "FAILED conn-app (bin) (exit 101)",
            "  thread 'config::matches' panicked at src/config.rs:1:2:",
            "  assertion failed: TOKEN=[REDACTED]",
            "  TOKEN=[REDACTED]",
            "==> 1 test target(s) failed in 9.0s: conn-app (bin)",
        ])

    def test_no_part_of_a_credential_with_spaces_or_line_ends_is_kept(self):
        pem = "-----{} SYNTHETIC KEY-----"
        for text, masked in {
            "a TOKEN='x\ny\nz' b": "a TOKEN=[REDACTED] b",
            '{"api_key" : "x \\" y", "n": "z"}': '{"api_key" : [REDACTED], "n": "z"}',
            "Bearer \"x y\" z": "Bearer [REDACTED] z",
            "PASS\x1b[31mWORD=\n'x y' z": "PASSWORD=\n[REDACTED] z",
            # Either quote could end the first value, so both values go.
            "secret: 'it TOKEN='x y' z": "secret: [REDACTED] z",
            'left TOKEN="x y\nright': "left TOKEN=[REDACTED]",
            f"a {pem.format('BEGIN')}\nx\n{pem.format('END')} b": "a [REDACTED] b",
            f"a {pem.format('BEGIN')}\nx": "a [REDACTED]",
            # What tests of a user interface compare stays readable.
            "left: Key { key: \"enter\", name: 'a b' }": "left: Key { key: \"enter\", name: 'a b' }",
        }.items():
            self.assertEqual(MOD._mask(text), masked)

    def test_a_long_line_is_cut_between_words_so_redaction_still_sees_whole_credentials(self):
        url = "https://user:" + "x" * 300 + "@host.test"
        self.assertEqual(MOD._clip(f"assertion failed: {url} refused"), "assertion failed: …")
        self.assertEqual(MOD._clip(url), "[long line omitted]")
        exact = "a " * 119 + "bc"
        self.assertEqual(MOD._clip(exact), exact)
        self.assertLessEqual(len(MOD._clip(exact + "d").encode()), MOD.RECAP_LINE_BYTES)

    def test_a_failed_run_ends_with_the_recap_and_the_target_count(self):
        with tempfile.TemporaryDirectory() as tmp:
            here = Path(tmp)
            bins = []
            for name in ("one", "two", "good"):
                script = here / name
                body = "exit 0" if name == "good" else f"cat <<'EOF'\n{cargo_output(name + '::case')}EOF\nexit 101"
                script.write_text(f"#!/bin/sh\n{body}\n")
                script.chmod(0o755)
                bins.append(MOD.TestBinary(name, name, "lib", here, script, 10))
            log = io.StringIO()
            real_run = MOD.subprocess.run

            def run(cmd, **kwargs):
                if cmd[0] == "cargo":
                    return MOD.subprocess.CompletedProcess(cmd, 0, "test result: ok\n")
                return real_run(cmd, **kwargs)

            with (
                mock.patch.object(MOD, "build_workspace_tests", return_value=bins),
                mock.patch.object(MOD, "_library_path_entries", return_value=[]),
                mock.patch.object(MOD.subprocess, "run", side_effect=run),
                contextlib.redirect_stdout(log),
                contextlib.redirect_stderr(log),
            ):
                self.assertEqual(MOD.main(), 1)
        end = log.getvalue().split("==> failure recap (full output above)\n")[1].splitlines()
        self.assertTrue(end[-1].startswith("==> 2 test target(s) failed in "), end[-1])
        self.assertEqual(len(end), 11)
        for name in ("one", "two"):
            self.assertIn(f"FAILED {name} (lib) (exit 101)", end)
            self.assertIn(f"  thread '{name}::case' (77) panicked at src/{name}.rs:10:5:", end)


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
            ("conn-app", "conn_app"),
            ("conn-cef-host", "multi_process"),
            ("conn-panel-service", "multi_process"),
            ("conn-cef-host", "live_cef"),
            ("conn-web", "host_session"),
            ("conn-ui", "conn_ui"),
        ]
        here = Path("/repo")
        bins = [MOD.TestBinary(package, target, "test", here, here / target, 10) for package, target in names]
        self.assertEqual([b.live for b in bins], [False, True, True, True, True, False])
        self.assertEqual([b.target for b in bins if b.alone], ["live_cef"])
        lock = threading.Lock()
        started = []
        running = set()
        overlaps = []
        # A rest target ends only once a shared live one has started, so the two groups do run side by side.
        live_started = threading.Event()

        def enter(name, live=False, alone=False):
            with lock:
                started.append(name)
                running.add((name, live, alone))
                if (
                    sum(live for _, live, _ in running) > 1
                    or (len(running) > 1 and any(alone for _, _, alone in running))
                    or len(running) > workers
                ):
                    overlaps.append(set(running))

        def leave(name, live=False, alone=False):
            with lock:
                running.discard((name, live, alone))

        def run_binary(_, binary):
            enter(binary.label, binary.live, binary.alone)
            if binary.live:
                if not binary.alone:
                    live_started.set()
                time.sleep(0.02)
            elif workers > 1:
                self.assertTrue(live_started.wait(5))
            leave(binary.label, binary.live, binary.alone)
            return binary.label, 0, 0.0, ""

        def run_doctests():
            enter("doc")
            leave("doc")
            return "doc", 0, 0.0, ""

        expected = sorted([b.label for b in bins] + ["doc"])
        for workers in (1, 2, 4):
            started.clear()
            live_started.clear()
            results = [r[0] for r in MOD.run_all(bins, workers, run_binary, run_doctests)]
            self.assertEqual(sorted(started), expected, "every target starts once")
            self.assertEqual(sorted(results), expected, "and is reported once")
            self.assertEqual(started[0], "conn-cef-host :: live_cef (test)", "alone, before all others")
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
