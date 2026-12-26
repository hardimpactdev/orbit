#!/usr/bin/env python3
"""Compile the GPUI workspace tests once, then run all compiled test binaries and doctests in parallel.

Why: `cargo test --locked --workspace` runs every compiled test binary strictly serially, so
independent `harness = false` integration binaries (`conn-panel-service` `multi_process`,
`conn-cef-host` `live_cef`, `conn-web` `host_session`) and `conn-app` unit tests queue behind one
another for ~4.5 minutes on a 16-24 core Mac. Discovering executables from Cargo's JSON build
stream guarantees exact parity with `cargo test --locked --workspace` (every crate and every test
target is executed; nothing is hardcoded or skipped) while running independent binaries across a
bounded worker pool with isolated per-worker `TMPDIR` and `CONN_GPUI_CEF_PROFILE_DIR`.

The `LIVE` binaries start real browser hosts and daemons and assert wall-clock bounds on them, so
they never overlap. `ALONE` runs first with nothing beside it: its hosts must exit cleanly, and
Chromium's own watchdog ends one whose shutdown takes 10 seconds. That shutdown waits for its helper
processes one after the other, which load from any other test can draw out. The other live binaries then take turns
on one worker while the rest of the workspace uses the others.
"""

from __future__ import annotations

from collections.abc import Callable, Iterator
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time


HEAVY_PRIORITY: dict[tuple[str, str], int] = {
    ("conn-panel-service", "multi-process"): 0,
    ("conn-cef-host", "live-cef"): 0,
    ("conn-app", "conn-app"): 1,
    ("conn-web", "host-session"): 2,
    ("conn-cef-host", "multi-process"): 2,
    ("conn-web", "ipc-shm"): 3,
}

# Binaries that start real hosts or daemons and time them: never two at once.
LIVE: frozenset[tuple[str, str]] = frozenset({
    ("conn-cef-host", "live-cef"),
    ("conn-cef-host", "multi-process"),
    ("conn-panel-service", "multi-process"),
    ("conn-web", "host-session"),
})

# The live binaries that also run with nothing else beside them, before all others.
ALONE: frozenset[tuple[str, str]] = frozenset({("conn-cef-host", "live-cef")})

# The label, exit code, seconds and output of one finished target.
Result = tuple[str, int, float, str]


@dataclass(frozen=True)
class TestBinary:
    package: str
    target: str
    kind: str
    manifest_dir: Path
    executable: Path
    priority: int

    @property
    def key(self) -> tuple[str, str]:
        return self.package, self.target.replace("_", "-")

    @property
    def live(self) -> bool:
        return self.key in LIVE

    @property
    def alone(self) -> bool:
        return self.key in ALONE

    @property
    def label(self) -> str:
        if self.kind in ("lib", "bin") and self.target.replace("_", "-") == self.package:
            return f"{self.package} ({self.kind})"
        return f"{self.package} :: {self.target} ({self.kind})"


def default_workers() -> int:
    raw = os.environ.get("CONN_GPUI_TEST_WORKERS", "").strip()
    if raw:
        try:
            n = int(raw)
            if n >= 1:
                return n
        except ValueError:
            pass
    cpus = os.cpu_count() or 4
    return max(2, min(4, cpus // 4))


def parse_test_binaries(json_lines: list[str]) -> list[TestBinary]:
    seen: set[str] = set()
    binaries: list[TestBinary] = []
    for line in json_lines:
        line = line.strip()
        if not line or not line.startswith("{"):
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if msg.get("reason") != "compiler-artifact":
            continue
        executable = msg.get("executable")
        profile = msg.get("profile") or {}
        if not executable or not profile.get("test"):
            continue
        if executable in seen:
            continue
        seen.add(executable)
        target = msg.get("target") or {}
        manifest_path = msg.get("manifest_path") or ""
        if not manifest_path:
            continue
        pkg_name = str(msg.get("package_id") or "")
        # Cargo package_id is e.g. "path+file:///.../conn-app#0.1.0" or "conn-app 0.1.0 (...)".
        # Extract the package name reliably from manifest_path's directory / target fallback or package_id.
        if "#" in pkg_name:
            head = pkg_name.split("#", 1)[0]
            tail = pkg_name.split("#", 1)[1]
            # Modern Cargo package_id format: "path+file:///path/to/crate#pkg@0.1.0" or ".../pkg#0.1.0"
            if "@" in tail:
                package = tail.split("@", 1)[0]
            else:
                package = Path(head).name
        else:
            package = pkg_name.split(" ", 1)[0] or Path(manifest_path).parent.name
        target_name = str(target.get("name") or Path(executable).name)
        kinds = target.get("kind") or []
        kind = str(kinds[0]) if kinds else "test"
        prio = HEAVY_PRIORITY.get((package, target_name.replace("_", "-")), 10)
        binaries.append(
            TestBinary(
                package=package,
                target=target_name,
                kind=kind,
                manifest_dir=Path(manifest_path).parent,
                executable=Path(executable),
                priority=prio,
            )
        )
    binaries.sort(key=lambda b: (b.priority, b.package, b.target, b.kind))
    return binaries


def build_workspace_tests(workspace_root: Path) -> list[TestBinary]:
    cmd = [
        "cargo",
        "test",
        "--locked",
        "--workspace",
        "--no-run",
        "--message-format=json-render-diagnostics",
    ]
    print(f"==> {' '.join(cmd)}", flush=True)
    t0 = time.monotonic()
    proc = subprocess.Popen(
        cmd,
        cwd=workspace_root,
        stdout=subprocess.PIPE,
        stderr=None,  # stream Cargo diagnostics directly to stderr
        text=True,
    )
    assert proc.stdout is not None
    lines = proc.stdout.readlines()
    rc = proc.wait()
    if rc != 0:
        raise SystemExit(rc)
    binaries = parse_test_binaries(lines)
    if not binaries:
        print("error: cargo --no-run produced zero test binaries", file=sys.stderr)
        raise SystemExit(1)
    dt = time.monotonic() - t0
    print(
        f"==> compiled {len(binaries)} test binaries in {dt:.1f}s; running with {default_workers()} workers",
        flush=True,
    )
    return binaries


def _library_path_entries(binaries: list[TestBinary], workspace_root: Path) -> list[str]:
    entries: list[str] = []
    seen: set[str] = set()
    for b in binaries:
        deps_dir = b.executable.parent
        profile_dir = deps_dir.parent
        for d in (deps_dir, profile_dir):
            s = str(d)
            if s not in seen and d.is_dir():
                seen.add(s)
                entries.append(s)
    # Include rustc sysroot lib dir if available (matches cargo test runtime env).
    sysroot = subprocess.run(
        ["rustc", "--print", "sysroot"],
        cwd=workspace_root,
        capture_output=True,
        text=True,
        check=False,
    )
    if sysroot.returncode == 0:
        lib_dir = Path(sysroot.stdout.strip()) / "lib"
        s = str(lib_dir)
        if s not in seen and lib_dir.is_dir():
            entries.append(s)
    return entries


def _short_tmp_base() -> Path:
    # Keep Unix domain socket paths well under macOS's 104-byte SUN_LEN cap.
    raw = os.environ.get("TMPDIR", "").rstrip("/")
    if raw and len(raw) <= 32 and Path(raw).is_dir():
        return Path(raw)
    return Path("/tmp")


def run_all(
    binaries: list[TestBinary],
    workers: int,
    run_binary: Callable[[int, TestBinary], Result],
    run_doctests: Callable[[], Result],
) -> Iterator[Result]:
    """Every target once, as each finishes: `ALONE` first, then the live ones in turn beside the rest."""
    shared = []
    for i, binary in enumerate(binaries):
        if binary.alone:
            yield run_binary(i, binary)
        else:
            shared.append((i, binary))
    with ThreadPoolExecutor(max_workers=1) as live, ThreadPoolExecutor(max_workers=max(1, workers - 1)) as pool:
        rest = pool if workers > 1 else live
        futures = [(live if b.live else rest).submit(run_binary, i, b) for i, b in shared]
        futures.append(rest.submit(run_doctests))
        for future in as_completed(futures):
            yield future.result()


def main() -> int:
    workspace_root = Path.cwd()
    binaries = build_workspace_tests(workspace_root)
    workers = default_workers()
    lib_entries = _library_path_entries(binaries, workspace_root)
    base_tmp = Path(tempfile.mkdtemp(prefix="gp.", dir=str(_short_tmp_base())))
    os.chmod(base_tmp, 0o700)
    parent_cef_profile = os.environ.get("CONN_GPUI_CEF_PROFILE_DIR", "").strip()
    failed: list[tuple[str, int, str]] = []
    t_run = time.monotonic()

    def run_binary(idx: int, binary: TestBinary) -> Result:
        work_tmp = base_tmp / f"t{idx}"
        tmp_dir = work_tmp / "t"
        cargo_tmp = work_tmp / "c"
        tmp_dir.mkdir(parents=True, exist_ok=True)
        cargo_tmp.mkdir(parents=True, exist_ok=True)
        env = os.environ.copy()
        env["TMPDIR"] = str(tmp_dir)
        env["CARGO_MANIFEST_DIR"] = str(binary.manifest_dir)
        env["CARGO_PKG_NAME"] = binary.package
        env["CARGO_TARGET_TMPDIR"] = str(cargo_tmp)
        if parent_cef_profile:
            cef_prof = Path(parent_cef_profile) / f"t{idx}"
            cef_prof.mkdir(parents=True, exist_ok=True)
            env["CONN_GPUI_CEF_PROFILE_DIR"] = str(cef_prof)
        if sys.platform == "darwin" and lib_entries:
            prev = env.get("DYLD_FALLBACK_LIBRARY_PATH", "")
            parts = list(lib_entries) + ([prev] if prev else [])
            env["DYLD_FALLBACK_LIBRARY_PATH"] = ":".join(parts)
        t0 = time.monotonic()
        proc = subprocess.run(
            [str(binary.executable)],
            cwd=binary.manifest_dir,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
        )
        dt = time.monotonic() - t0
        shutil.rmtree(work_tmp, ignore_errors=True)
        return binary.label, proc.returncode, dt, proc.stdout

    def run_doctests() -> Result:
        t0 = time.monotonic()
        proc = subprocess.run(
            ["cargo", "test", "--locked", "--workspace", "--doc"],
            cwd=workspace_root,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
        )
        dt = time.monotonic() - t0
        return "workspace --doc", proc.returncode, dt, proc.stdout

    try:
        for label, rc, dt, out in run_all(binaries, workers, run_binary, run_doctests):
            summary = ""
            for line in reversed(out.splitlines()):
                if "test result:" in line:
                    summary = f" — {line.strip()}"
                    break
            status = "ok" if rc == 0 else f"FAILED (exit {rc})"
            print(f"  [{status} {dt:5.1f}s] {label}{summary}", flush=True)
            if rc != 0:
                failed.append((label, rc, out))
                print(f"--- output: {label} ---\n{out}\n--- end: {label} ---", flush=True)
    finally:
        shutil.rmtree(base_tmp, ignore_errors=True)

    total_dt = time.monotonic() - t_run
    if failed:
        print(
            f"==> {len(failed)} test target(s) failed in {total_dt:.1f}s: "
            + ", ".join(label for label, _, _ in failed),
            file=sys.stderr,
            flush=True,
        )
        return 1
    print(
        f"==> all {len(binaries)} test binaries + doctests passed in {total_dt:.1f}s",
        flush=True,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
