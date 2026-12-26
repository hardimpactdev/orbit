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
they never overlap. `ALONE` runs first with nothing beside it: its hosts must exit within the 3
seconds before their client kills them, and Chromium's shutdown waits for its helper processes one
after the other, which load from any other test can draw out. The other live binaries then take turns
on one worker while the rest of the workspace uses the others.

Each failed target's whole output is printed as it finishes. A short recap of every failure is printed
again at the very end, because the red-CI brief shows only the last few KiB of the job log.
"""

from __future__ import annotations

from collections.abc import Callable, Iterator
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
import json
import os
from pathlib import Path
import re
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

# The recap and the target count after it must fit, with GitHub's own `##[error]` line, in the 3.5 KiB of
# log that a red-CI brief quotes (`LOG_TAIL_BYTES` in crates/ext-tasks/src/pulls/red_ci.rs). GitHub adds a
# timestamp to every line.
RECAP_BYTES = 3000
RECAP_LINE_BYTES = 240
TIMESTAMP_BYTES = 29
# A target gets its own lines when at least this much of them fits beside the names of all the others.
RECAP_TARGET_BYTES = 300

ESCAPE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
# Credentials that hold spaces or line ends: the key before a quoted value, and a PEM block. The keys are
# those of crates/redact/src/lib.rs, or wider. That redactor still masks every other form in the log.
PEM = re.compile(r"-----BEGIN [A-Z0-9 ]+-----.*?(?:-----END [A-Z0-9 ]+-----|\Z)", re.DOTALL)
QUOTED_KEY = re.compile(
    r"""(?:(?:TOKENS?|SECRETS?|PASSWORDS?|PASSWD|PASSPHRASE|CREDENTIALS?|BEARER|APIKEY|APPKEY|PRIVATEKEY|JITCONFIG
    |[_-]KEYS?)(?:[_-](?:HASH|BASE))?"?\s*[=:]\s*|BEARER\s+)(?=["'])""",
    re.ASCII | re.IGNORECASE | re.VERBOSE,
)
QUOTED_VALUES = {
    '"': (re.compile(r'"[^"]*"'), re.compile(r'"(?:\\.|[^"\\])*"', re.DOTALL)),
    "'": (re.compile(r"'[^']*'"), re.compile(r"'(?:\\.|[^'\\])*'", re.DOTALL)),
}

TEST_HEADER = re.compile(r"---- (.+) stdout ----")
TEST_FAILED = re.compile(r"test (.+?)(?: - should panic)? \.\.\. FAILED")
CAUSES = ("panicked at ", "assertion ", "error[E", "fatal runtime error", "Traceback (most recent call last):")

# A backtrace frame that a panic message carries itself, as GPUI's test scheduler prints it.
FRAME = re.compile(r"\d+: (?:0x[0-9a-f]+ - )?[<\w]\S*::")
# Where Cargo unpacks dependencies. Without it a panic inside one keeps its file and line in the recap.
REGISTRY = re.compile(r"/\S*/registry/src/[^/\s]+/")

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


def _mask(out: str) -> str:
    """`out` without the credentials that a cut or a dropped line could split.

    Log redaction finds the end of a quoted value by its closing quote. Without that quote it reads on to the
    next one, which can open another credential and leave it in the clear. So the recap keeps no part of one.
    """
    out = PEM.sub("[REDACTED]", ESCAPE.sub("", out))
    kept: list[str] = []
    copied = 0
    for key in QUOTED_KEY.finditer(out):
        start = key.end()
        # An unclosed value may go on to the end. Values can overlap when their quotes are ambiguous: mask both.
        matches = [value.match(out, start) for value in QUOTED_VALUES[out[start]]]
        end = max((match.end() for match in matches if match), default=len(out))
        if start >= copied:
            kept += [out[copied:start], "[REDACTED]"]
        copied = max(copied, end)
    return "".join([*kept, out[copied:]])


def _clip(line: str, limit: int = RECAP_LINE_BYTES) -> str:
    """`line` in at most `limit` bytes, cut only between words.

    A word cut in half could be a credential that log redaction no longer recognizes.
    """
    line = line.rstrip()
    if len(line.encode()) <= limit:
        return line
    head = line.encode()[: limit - len(" …".encode()) + 1].decode(errors="ignore")
    cut = max(head.rfind(" "), head.rfind("\t"))
    if not head[: max(cut, 0)].strip():
        return "[long line omitted]"
    return f"{head[:cut].rstrip()} …"


def _name_list(prefix: str, names: list[str], limit: int) -> str:
    """`prefix` and as many whole `names` as fit in `limit` bytes, with the number left out."""
    for count in range(len(names), 0, -1):
        more = f" and {len(names) - count} more" if count < len(names) else ""
        line = f"{prefix}: {', '.join(names[:count])}{more}"
        if len(line.encode()) <= limit:
            return line
    return prefix


def _causes(lines: list[str]) -> list[list[str]]:
    """Each panic, assertion or error in `lines`, with the few message lines under it."""
    blocks: list[list[str]] = []
    block: list[str] | None = None
    for line in lines:
        text = line.strip()
        if not text or text.startswith(("note: ", "stack backtrace:")) or FRAME.match(text):
            block = None
        elif "panicked at " in text or (
            block is None and not text.startswith("test ") and any(cause in text for cause in CAUSES)
        ):
            block = [line]
            blocks.append(block)
        elif block is not None and len(block) < 5:
            block.append(line)
    return blocks


def _failures(out: str) -> tuple[list[str], list[tuple[str | None, list[str]]]]:
    """The failed tests a target's output names, and its failures: the first of each test before all others."""
    names: dict[str, None] = {}
    sections: list[tuple[str | None, list[str]]] = [(None, [])]
    for line in out.split("\n"):
        text = line.strip()
        if header := TEST_HEADER.fullmatch(text):
            names[header[1]] = None
            sections.append((header[1], []))
        elif text == "failures:":
            sections.append((None, []))
        else:
            if result := TEST_FAILED.fullmatch(text):
                names[result[1]] = None
            sections[-1][1].append(line)
    first: list[tuple[str | None, list[str]]] = []
    others: list[tuple[str | None, list[str]]] = []
    for name, lines in sections:
        blocks = _causes(lines)
        if name is not None and not blocks:
            # A test that returned an error prints it without a panic.
            blocks = [[line for line in lines if line.strip()][:3]]
        for i, block in enumerate(blocks):
            (first if name is not None and i == 0 else others).append((name, block))
    failures = first + others
    if not failures:
        failures = [(None, [line for line in out.split("\n") if line.strip()][-3:])]
    return list(names), failures


def _logged(lines: list[str]) -> int:
    """The bytes `lines` take in a job log."""
    return sum(len(line.encode()) + 1 + TIMESTAMP_BYTES for line in lines)


def _entries(failures: list[tuple[str | None, list[str]]]) -> list[tuple[str | None, list[str]]]:
    """The recap lines of each failure, with the test's name unless its panic line already holds it."""
    entries = []
    for name, block in failures:
        lines = [_clip(f"  {REGISTRY.sub('', line)}") for line in block]
        if name is not None and not any(f"'{name}'" in line for line in lines[:1]):
            lines.insert(0, _clip(f"  ---- {name} stdout ----"))
        entries.append((name, lines))
    return entries


def _fit(names: list[str], entries: list[tuple[str | None, list[str]]], budget: int) -> list[str]:
    """The lines of `entries` that fit in `budget` logged bytes, then the names of the tests that do not."""
    whole = [line for _, lines in entries for line in lines]
    if _logged(whole) <= budget:
        return whole
    room = budget - min(budget // 3, RECAP_LINE_BYTES) if len(names) > 1 else budget
    kept: list[str] = []
    shown: set[str | None] = set()
    for name, lines in entries:
        fitting = 0
        while fitting < len(lines) and _logged(kept + lines[: fitting + 1]) <= room:
            fitting += 1
        kept += lines[:fitting]
        if fitting < len(lines):
            break
        shown.add(name)
    rest = [name for name in names if name not in shown]
    limit = min(RECAP_LINE_BYTES, budget - _logged(kept) - 1 - TIMESTAMP_BYTES)
    if rest and limit >= 40:
        kept.append(_name_list(f"  not shown in full ({len(rest)})", rest, limit))
    return kept


def failure_recap(failed: list[tuple[str, int, str]], seconds: float) -> str:
    """The failed targets with their failed tests and panics, then the target count: at most `RECAP_BYTES` of log.

    Naming every target comes before showing why each failed: the first ones are shown as far as the names of
    all the others leave room. Only when the names alone pass the bound are some left out, and counted.
    """
    title = "==> failure recap (full output above)"
    names = [label for label, _, _ in failed]
    count = f"==> {len(failed)} test target(s) failed in {seconds:.1f}s"
    labels = [_clip(f"FAILED {label} (exit {rc})") for label, rc, _ in failed]
    targets = []
    for i, (_, _, out) in enumerate(failed):
        tests, failures = _failures(_mask(out))
        entries = _entries(failures)
        targets.append((_logged([line for _, lines in entries for line in lines]), i, tests, entries))
    # What each target's own lines take at least, its label included.
    least = [
        max(_logged([label]), min(_logged([label]) + size, RECAP_TARGET_BYTES))
        for label, (size, *_) in zip(labels, targets)
    ]
    for shown in range(len(failed), -1, -1):
        rest = names[shown:]
        others = [f"also FAILED ({len(rest)}): {', '.join(rest)}"] if rest else []
        if _logged([title, *others, count]) + sum(least[:shown]) <= RECAP_BYTES:
            break
    else:
        shown, rest = 1, names[1:]
        room = RECAP_BYTES - _logged([title, count]) - least[0] - 1 - TIMESTAMP_BYTES
        others = [_name_list(f"also FAILED ({len(rest)})", rest, room)]
    budget = RECAP_BYTES - _logged([title, *labels[:shown], *others, count])
    # The smallest first, so what they leave goes to the targets that need more than an equal share.
    details: dict[int, list[str]] = {}
    ordered = sorted(targets[:shown], key=lambda target: target[:2])
    for left, (_, i, tests, entries) in zip(range(shown, 0, -1), ordered):
        details[i] = _fit(tests, entries, budget // left)
        budget -= _logged(details[i])
    blocks = [line for i, label in enumerate(labels[:shown]) for line in [label, *details[i]]]
    return "\n".join([title, *blocks, *others, count])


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
        print(failure_recap(failed, total_dt), file=sys.stderr, flush=True)
        return 1
    print(
        f"==> all {len(binaries)} test binaries + doctests passed in {total_dt:.1f}s",
        flush=True,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
