#!/usr/bin/env python3
"""Auditable installer and read-only verifier for Orbit's pinned native macOS ARM64
GitHub Actions Scale Set runner (2.339.0) and bootstrap entrypoint.

Security boundaries:
- Installs strictly into a dedicated root-owned controller tree (/opt/orbit-ci by default),
  never into /private/var/run (group-writable 0775 root:daemon on macOS) or personal /Users paths.
- Pins exact upstream tarball SHA-256, 6 critical runner binary/script SHA-256s, canonical
  extracted tree SHA-256, and bootstrap script SHA-256.
- Enforces a pristine runner bundle (never invokes config.sh, never registers standalone runners,
  never writes credentials, tokens, or JIT configs anywhere on disk).
- Read-only `verify` and `check-config` subcommands audit the host without mutating state.
"""

from __future__ import annotations

import argparse
import ctypes
import errno
import grp
import hashlib
import json
import os
import platform
import pwd
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request
from pathlib import Path
from typing import Callable, Dict, List, Optional, Sequence, Tuple

SCHEMA_VERSION = 1
ALLOWED_NODE = "nick"
RUNNER_USER = "ci-runner"
RUNNER_UID = 503
CONTROLLER_ROOT = "/opt/orbit-ci"
DEFAULT_AGENT_CONFIG = "/Library/Application Support/Orbit/agent/config.json"
DEFAULT_AGENT_STATE_DIR = "/Library/Application Support/Orbit/agent"
HOME_ISOLATION_ACL_SPEC = f"user:{RUNNER_USER} deny list,search"
ISOLATION_PROBE_CHILD = ".orbit-ci-isolation-probe-nonexistent"
ISOLATION_PROBE_TIMEOUT_SECS = 5.0

PROBE_EXIT_ISOLATED = 0
PROBE_EXIT_DROP_FAILED = 20
PROBE_EXIT_LIST_ALLOWED = 21
PROBE_EXIT_LIST_AMBIGUOUS = 22
PROBE_EXIT_TRAVERSE_ALLOWED = 23
PROBE_EXIT_TRAVERSE_AMBIGUOUS = 24
PROBE_EXIT_CHDIR_ALLOWED = 25
PROBE_EXIT_CHDIR_AMBIGUOUS = 26
PROBE_EXIT_ACCESS_READ_ALLOWED = 27
PROBE_EXIT_ACCESS_EXEC_ALLOWED = 28
PROBE_EXIT_ACCESS_WRITE_ALLOWED = 29

OPERATOR_QUARANTINE_RECOVERY_HINT = (
    "Safe recovery: inspect remaining ci-runner (uid 503) processes with `ps -u ci-runner`, "
    "wait for or stop only verified stray ci-runner helpers (never signal unrelated processes), "
    "remove leftover files under /opt/orbit-ci/jobs/<slot> only once zero ci-runner processes remain, "
    "or reboot; orbit-agent automatically verifies absence and clears quarantine on restart or next job admission."
)

RUNNER_VERSION = "2.339.0"
RUNNER_PLATFORM = "osx-arm64"
RUNNER_TARBALL = f"actions-runner-{RUNNER_PLATFORM}-{RUNNER_VERSION}.tar.gz"
RUNNER_URL = (
    f"https://github.com/actions/runner/releases/download/"
    f"v{RUNNER_VERSION}/{RUNNER_TARBALL}"
)
RUNNER_SHA256 = "663c02b9a236af59c56083952e19e0e8a92db6118f6dd6bb57f65bb40085d1a0"
RUNNER_TREE_SHA256 = "8952b4b96344afb20314c52cd9ce0f07b1a559cfb73606142165ae9927874fc1"
BOOTSTRAP_SHA256 = "e7fd6cf8a7a540f6f52a7ca00ef70382696ea0feb584c082200a56bad265f1ce"

KEY_FILES: Dict[str, str] = {
    "run.sh": "b39d7e0ca921a3189f7fe4e0a2f686b46719d4ccc2647f156f14407ec4517e8f",
    "run-helper.sh.template": "8f77c9f7648a6ef472d3e5d8ab769e688032ceb75c2f5a0c6e00982b5b58dac3",
    "bin/Runner.Listener": "8a4bcfbff12327b99e5c059e436869b524582613936e20667a349186eb2d4bea",
    "bin/Runner.Listener.dll": "862a0a792ee52b980ad4d393a1f0ac305a1a38b407a0bad44f083e0ce90a4fcf",
    "bin/Runner.Worker": "b720dd2be267e1eb6bcfede9e2f8364b11c1e4b27ef4c22740b91871e96d898b",
    "bin/Runner.Worker.dll": "7879e6d86243bb6c70bc697bdbdb6d1dd02ab5fd2f214e425e0d50f41b669735",
}

FORBIDDEN_TOP_LEVEL = frozenset(
    {
        ".runner",
        ".credentials",
        ".credentials_rsaparams",
        ".service",
        ".env",
        ".path",
        ".options",
        "run-helper.sh",
        "_diag",
        "_work",
        "svc.sh",
        ".DS_Store",
    }
)

FORBIDDEN_ANYWHERE = frozenset(
    {
        ".runner",
        ".credentials",
        ".credentials_rsaparams",
        ".DS_Store",
    }
)

MAX_TREE_DEPTH = 32


class BootstrapError(RuntimeError):
    """Raised when any integrity, permission, or host-policy check fails."""


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(65536)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def is_personal_users_path(path: Path) -> bool:
    return path == Path("/Users") or Path("/Users") in path.parents


def resolve_in_tree_relative_symlink(rel_dir: str, target: str) -> str:
    if not target or target.startswith("/") or "\x00" in target:
        raise BootstrapError(
            f"symlink target {target!r} must be a non-empty relative in-tree path"
        )
    parts: List[str] = [] if not rel_dir else rel_dir.split("/")
    for comp in target.split("/"):
        if comp in ("", "."):
            continue
        if comp == "..":
            if not parts:
                raise BootstrapError(
                    f"symlink target {target!r} escapes runner source root"
                )
            parts.pop()
        else:
            parts.append(comp)
    if not parts:
        raise BootstrapError(f"symlink target {target!r} resolves to bundle root")
    return "/".join(parts)


def verify_dir_chain(
    path: Path,
    require_root_owned: bool,
    allow_missing_tail: bool = False,
) -> None:
    if not path.is_absolute():
        raise BootstrapError(f"path {path} must be absolute")
    if is_personal_users_path(path):
        raise BootstrapError(f"path {path} must not reside inside personal /Users paths")
    if any(part in (".", "..") for part in path.parts):
        raise BootstrapError(f"path {path} must be canonical without '.' or '..'")

    cur = Path("/")
    for part in path.parts[1:]:
        cur = cur / part
        try:
            st = os.lstat(cur)
        except FileNotFoundError:
            if allow_missing_tail:
                return
            raise BootstrapError(f"required directory {cur} does not exist") from None
        if stat.S_ISLNK(st.st_mode):
            raise BootstrapError(f"refusing symlink ancestor {cur}")
        if not stat.S_ISDIR(st.st_mode):
            raise BootstrapError(f"ancestor {cur} is not a directory")
        mode = stat.S_IMODE(st.st_mode)
        if require_root_owned:
            if st.st_uid != 0:
                raise BootstrapError(
                    f"directory {cur} must be owned by root (found uid {st.st_uid})"
                )
            if mode & 0o022:
                raise BootstrapError(
                    f"directory {cur} must not be group- or world-writable (mode {mode:04o})"
                )
        elif (mode & 0o1000 == 0) and (mode & 0o022):
            raise BootstrapError(
                f"directory {cur} must not be group- or world-writable (mode {mode:04o})"
            )


def compute_tree_audit(
    source_dir: Path,
    require_root_owned: bool,
) -> Tuple[str, Dict[str, str]]:
    """Audits a pristine runner tree (matching Rust's `verify_local_production_bootstrap`)
    and returns `(canonical_tree_sha256, regular_file_hashes)`."""
    verify_dir_chain(source_dir, require_root_owned, allow_missing_tail=False)
    entries: List[Tuple[str, str, str]] = []
    regular_files: Dict[str, str] = {}
    symlinks: List[Tuple[str, str]] = []

    def walk(cur_dir: Path, rel_dir: str, depth: int) -> None:
        if depth > MAX_TREE_DEPTH:
            raise BootstrapError(
                f"runner source {cur_dir} exceeds maximum depth {MAX_TREE_DEPTH}"
            )
        for name in sorted(os.listdir(cur_dir)):
            if (depth == 0 and name in FORBIDDEN_TOP_LEVEL) or (
                name in FORBIDDEN_ANYWHERE
            ):
                raise BootstrapError(
                    f"runner source {source_dir} is not pristine: forbidden entry {name!r}"
                )
            child = cur_dir / name
            rel = name if not rel_dir else f"{rel_dir}/{name}"
            st = os.lstat(child)
            mode = stat.S_IMODE(st.st_mode)
            if require_root_owned and st.st_uid != 0:
                raise BootstrapError(
                    f"runner source entry {child} must be owned by root (found uid {st.st_uid})"
                )
            if stat.S_ISREG(st.st_mode):
                if mode & 0o022:
                    raise BootstrapError(
                        f"runner source entry {child} is group/world-writable (mode {mode:04o})"
                    )
                if mode & 0o6000:
                    raise BootstrapError(
                        f"runner source entry {child} has setuid/setgid bits (mode {mode:04o})"
                    )
                digest = sha256_file(child)
                exe = "1" if (mode & 0o111) else "0"
                entries.append(("F", rel, f"{exe}:{digest}"))
                regular_files[rel] = digest
            elif stat.S_ISDIR(st.st_mode):
                if mode & 0o022:
                    raise BootstrapError(
                        f"runner source entry {child} is group/world-writable (mode {mode:04o})"
                    )
                if mode & 0o6000:
                    raise BootstrapError(
                        f"runner source entry {child} has setuid/setgid bits (mode {mode:04o})"
                    )
                entries.append(("D", rel, ""))
                walk(child, rel, depth + 1)
            elif stat.S_ISLNK(st.st_mode):
                if rel == "run.sh":
                    raise BootstrapError("runner source run.sh must not be a symlink")
                target = os.readlink(child)
                resolved = resolve_in_tree_relative_symlink(rel_dir, target)
                entries.append(("L", rel, target))
                symlinks.append((rel, resolved))
            else:
                raise BootstrapError(
                    f"runner source entry {child} has unsupported non-regular file type"
                )

    walk(source_dir, "", 0)

    if "run.sh" not in regular_files:
        raise BootstrapError(f"runner source {source_dir} is missing regular file run.sh")
    run_st = os.lstat(source_dir / "run.sh")
    if (stat.S_IMODE(run_st.st_mode) & 0o111) == 0:
        raise BootstrapError(f"runner source {source_dir / 'run.sh'} is not executable")

    for rel_link, resolved_target in symlinks:
        if resolved_target not in regular_files:
            raise BootstrapError(
                f"runner source symlink {rel_link!r} -> {resolved_target!r} does not target a regular file inside {source_dir}"
            )

    entries.sort(key=lambda item: (item[1], item[0]))
    tree_h = hashlib.sha256()
    for kind, rel, val in entries:
        if kind == "D":
            tree_h.update(f"D\t{rel}\n".encode("utf-8"))
        elif kind == "L":
            tree_h.update(f"L\t{rel}\t{val}\n".encode("utf-8"))
        else:
            tree_h.update(f"F\t{rel}\t{val}\n".encode("utf-8"))
    return tree_h.hexdigest(), regular_files


def safe_extract_tarball(tarball_path: Path, dest_dir: Path) -> None:
    """Safely extracts a verified runner tarball into `dest_dir`, refusing unsafe entries."""
    with tarfile.open(tarball_path, "r:gz") as tf:
        members = tf.getmembers()
        if not members:
            raise BootstrapError("runner tarball is empty")

        pending_links: List[Tuple[str, str]] = []
        extracted_regulars = set()

        for member in members:
            raw_name = member.name
            if raw_name in (".", "./"):
                continue
            rel = raw_name[2:] if raw_name.startswith("./") else raw_name
            rel = rel.rstrip("/")
            if not rel:
                continue
            if rel.startswith("/") or "\x00" in rel:
                raise BootstrapError(f"refusing absolute/invalid tar member {raw_name!r}")
            parts = rel.split("/")
            if any(p in ("", ".", "..") for p in parts):
                raise BootstrapError(f"refusing traversal tar member {raw_name!r}")
            if len(parts) > MAX_TREE_DEPTH:
                raise BootstrapError(f"tar member {raw_name!r} exceeds depth limit")
            if (len(parts) == 1 and parts[0] in FORBIDDEN_TOP_LEVEL) or (
                parts[-1] in FORBIDDEN_ANYWHERE
            ):
                raise BootstrapError(f"refusing non-pristine tar member {raw_name!r}")
            if member.mode & 0o6000:
                raise BootstrapError(
                    f"refusing setuid/setgid tar member {raw_name!r} (mode {member.mode:04o})"
                )

            target_path = dest_dir / rel
            if member.isdir():
                target_path.mkdir(parents=True, exist_ok=True)
                os.chmod(target_path, 0o755)
            elif member.isreg():
                target_path.parent.mkdir(parents=True, exist_ok=True)
                src = tf.extractfile(member)
                if src is None:
                    raise BootstrapError(f"unable to read regular tar member {raw_name!r}")
                with src, target_path.open("wb") as dst:
                    shutil.copyfileobj(src, dst, length=65536)
                file_mode = 0o755 if (member.mode & 0o111) else 0o644
                os.chmod(target_path, file_mode)
                extracted_regulars.add(rel)
            elif member.issym():
                if rel == "run.sh":
                    raise BootstrapError("refusing symlink for run.sh in tar archive")
                rel_dir = "/".join(parts[:-1])
                resolved = resolve_in_tree_relative_symlink(rel_dir, member.linkname)
                target_path.parent.mkdir(parents=True, exist_ok=True)
                os.symlink(member.linkname, target_path)
                pending_links.append((rel, resolved))
            else:
                raise BootstrapError(
                    f"refusing unsupported tar member type for {raw_name!r}"
                )

        for rel_link, resolved in pending_links:
            if resolved not in extracted_regulars:
                raise BootstrapError(
                    f"tar symlink {rel_link!r} -> {resolved!r} does not resolve to an extracted regular file"
                )


def atomic_write_file(path: Path, data: bytes, mode: int, chown_root: bool) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.tmp.", dir=path.parent)
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        os.chmod(tmp_path, mode)
        if chown_root:
            os.chown(tmp_path, 0, 0)
        os.replace(tmp_path, path)
    except Exception:
        tmp_path.unlink(missing_ok=True)
        raise


def chown_tree_root_nofollow(root: Path) -> None:
    os.lchown(root, 0, 0)
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        dp = Path(dirpath)
        for name in dirnames:
            os.lchown(dp / name, 0, 0)
        for name in filenames:
            os.lchown(dp / name, 0, 0)


def download_verified_tarball(url: str, dest: Path, expected_sha256: str) -> None:
    if not url.startswith("https://"):
        raise BootstrapError(f"refusing non-HTTPS runner download URL: {url}")
    req = urllib.request.Request(
        url,
        headers={"User-Agent": "orbit-ci-macos-bootstrap-installer/1.0"},
    )
    h = hashlib.sha256()
    with urllib.request.urlopen(req, timeout=120) as resp, dest.open("wb") as out:
        final_url = resp.geturl()
        if not final_url.startswith("https://"):
            raise BootstrapError(f"refusing non-HTTPS redirect target: {final_url}")
        while True:
            chunk = resp.read(65536)
            if not chunk:
                break
            h.update(chunk)
            out.write(chunk)
        out.flush()
        os.fsync(out.fileno())
    actual = h.hexdigest()
    if actual != expected_sha256:
        dest.unlink(missing_ok=True)
        raise BootstrapError(
            f"downloaded tarball SHA-256 mismatch: expected {expected_sha256}, got {actual}"
        )


def install_runner(
    root: Path,
    bootstrap_src: Path,
    tarball_path: Optional[Path],
    runner_version: str = RUNNER_VERSION,
    runner_platform: str = RUNNER_PLATFORM,
    tarball_name: str = RUNNER_TARBALL,
    expected_tarball_sha256: str = RUNNER_SHA256,
    expected_tree_sha256: str = RUNNER_TREE_SHA256,
    expected_bootstrap_sha256: str = BOOTSTRAP_SHA256,
    expected_key_files: Optional[Dict[str, str]] = None,
    fixture_mode: bool = False,
) -> Path:
    key_files = KEY_FILES if expected_key_files is None else expected_key_files
    require_root = not fixture_mode

    if not fixture_mode:
        if platform.system() != "Darwin":
            raise BootstrapError(
                f"native macOS runner install requires macOS (found {platform.system()})"
            )
        if platform.machine().lower() not in ("arm64", "aarch64"):
            raise BootstrapError(
                f"native macOS runner install requires arm64 (found {platform.machine()})"
            )
        if os.geteuid() != 0:
            raise BootstrapError("native macOS runner install must run as root (euid 0)")

    verify_dir_chain(root, require_root_owned=require_root, allow_missing_tail=True)

    bootstrap_bytes = bootstrap_src.read_bytes()
    actual_bootstrap_sha = sha256_bytes(bootstrap_bytes)
    if actual_bootstrap_sha != expected_bootstrap_sha256:
        raise BootstrapError(
            f"bootstrap source {bootstrap_src} SHA-256 mismatch: expected {expected_bootstrap_sha256}, got {actual_bootstrap_sha}"
        )

    # Create locked controller hierarchy.
    dirs_and_modes = [
        (root, 0o755),
        (root / "lock", 0o700),
        (root / "libexec", 0o755),
        (root / "runner", 0o755),
        (root / "jobs", 0o711),
        (root / "tools", 0o755),
        (root / "tools" / "bin", 0o755),
    ]
    for directory, mode in dirs_and_modes:
        try:
            st = os.lstat(directory)
        except FileNotFoundError:
            directory.mkdir(parents=False, exist_ok=False)
        else:
            if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
                raise BootstrapError(
                    f"refusing symlink or non-directory controller path {directory}"
                )
        os.chmod(directory, mode)
        if require_root:
            os.chown(directory, 0, 0)

    # Install auditable bootstrap entrypoint atomically.
    entrypoint_dest = root / "libexec" / "orbit-ci-macos-bootstrap"
    atomic_write_file(entrypoint_dest, bootstrap_bytes, 0o755, chown_root=require_root)

    # Obtain & verify pinned tarball before extraction.
    with tempfile.TemporaryDirectory(prefix="orbit-ci-stage-", dir=root / "runner") as stage_tmp:
        stage_root = Path(stage_tmp)
        os.chmod(stage_root, 0o700)
        if tarball_path is not None:
            actual_tar_sha = sha256_file(tarball_path)
            if actual_tar_sha != expected_tarball_sha256:
                raise BootstrapError(
                    f"tarball {tarball_path} SHA-256 mismatch: expected {expected_tarball_sha256}, got {actual_tar_sha}"
                )
            verified_tarball = tarball_path
        else:
            verified_tarball = stage_root / tarball_name
            download_verified_tarball(RUNNER_URL, verified_tarball, expected_tarball_sha256)

        extracted = stage_root / runner_version
        extracted.mkdir(mode=0o755)
        safe_extract_tarball(verified_tarball, extracted)

        if platform.system() == "Darwin":
            subprocess.run(
                ["/usr/bin/xattr", "-dr", "com.apple.quarantine", str(extracted)],
                check=False,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )

        if require_root:
            chown_tree_root_nofollow(extracted)

        tree_sha, regular_hashes = compute_tree_audit(extracted, require_root_owned=require_root)
        for rel, expected_digest in key_files.items():
            actual_digest = regular_hashes.get(rel)
            if actual_digest != expected_digest:
                raise BootstrapError(
                    f"extracted key file {rel!r} SHA-256 mismatch: expected {expected_digest}, got {actual_digest}"
                )
        if tree_sha != expected_tree_sha256:
            raise BootstrapError(
                f"extracted tree SHA-256 mismatch: expected {expected_tree_sha256}, got {tree_sha}"
            )

        final_runner_dir = root / "runner" / runner_version
        backup_dir = stage_root / "previous"
        if final_runner_dir.exists() or final_runner_dir.is_symlink():
            if final_runner_dir.is_symlink():
                final_runner_dir.unlink()
            else:
                os.replace(final_runner_dir, backup_dir)
        os.replace(extracted, final_runner_dir)

    manifest = {
        "schema_version": SCHEMA_VERSION,
        "runner_version": runner_version,
        "platform": runner_platform,
        "tarball_name": tarball_name,
        "tarball_sha256": expected_tarball_sha256,
        "tree_sha256": expected_tree_sha256,
        "bootstrap_sha256": expected_bootstrap_sha256,
        "key_files": dict(sorted(key_files.items())),
    }
    manifest_dest = root / "runner" / f"{runner_version}.manifest.json"
    atomic_write_file(
        manifest_dest,
        (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode("utf-8"),
        0o644,
        chown_root=require_root,
    )
    return manifest_dest


def verify_install(
    root: Path,
    runner_version: str = RUNNER_VERSION,
    runner_platform: str = RUNNER_PLATFORM,
    tarball_name: str = RUNNER_TARBALL,
    expected_tarball_sha256: str = RUNNER_SHA256,
    expected_tree_sha256: str = RUNNER_TREE_SHA256,
    expected_bootstrap_sha256: str = BOOTSTRAP_SHA256,
    expected_key_files: Optional[Dict[str, str]] = None,
    require_root_owned: bool = True,
) -> Dict[str, object]:
    key_files = KEY_FILES if expected_key_files is None else expected_key_files
    verify_dir_chain(root, require_root_owned=require_root_owned, allow_missing_tail=False)

    # 1. Verify root-only lock directory (`0700`).
    lock_dir = root / "lock"
    verify_dir_chain(lock_dir, require_root_owned=require_root_owned, allow_missing_tail=False)
    lock_mode = stat.S_IMODE(os.lstat(lock_dir).st_mode)
    if lock_mode & 0o077:
        raise BootstrapError(
            f"controller lock directory {lock_dir} must be mode 0700 (found {lock_mode:04o})"
        )

    # 2. Verify jobs root (`0711` or `0700`) and independent tools/bin directory.
    jobs_dir = root / "jobs"
    verify_dir_chain(jobs_dir, require_root_owned=require_root_owned, allow_missing_tail=False)
    tools_bin_dir = root / "tools" / "bin"
    verify_dir_chain(tools_bin_dir, require_root_owned=require_root_owned, allow_missing_tail=False)

    # 3. Verify bootstrap entrypoint.
    entrypoint = root / "libexec" / "orbit-ci-macos-bootstrap"
    verify_dir_chain(entrypoint.parent, require_root_owned=require_root_owned, allow_missing_tail=False)
    try:
        ep_st = os.lstat(entrypoint)
    except FileNotFoundError:
        raise BootstrapError(f"bootstrap entrypoint {entrypoint} does not exist") from None
    if stat.S_ISLNK(ep_st.st_mode) or not stat.S_ISREG(ep_st.st_mode):
        raise BootstrapError(f"bootstrap entrypoint {entrypoint} must be a regular file")
    ep_mode = stat.S_IMODE(ep_st.st_mode)
    if require_root_owned and ep_st.st_uid != 0:
        raise BootstrapError(f"bootstrap entrypoint {entrypoint} must be root-owned")
    if (ep_mode & 0o111) == 0 or (ep_mode & 0o6022) != 0:
        raise BootstrapError(
            f"bootstrap entrypoint {entrypoint} has unsafe permissions {ep_mode:04o}"
        )
    ep_sha = sha256_file(entrypoint)
    if ep_sha != expected_bootstrap_sha256:
        raise BootstrapError(
            f"bootstrap entrypoint {entrypoint} SHA-256 mismatch: expected {expected_bootstrap_sha256}, got {ep_sha}"
        )

    # 4. Verify sibling manifest.
    manifest_path = root / "runner" / f"{runner_version}.manifest.json"
    verify_dir_chain(manifest_path.parent, require_root_owned=require_root_owned, allow_missing_tail=False)
    try:
        mf_st = os.lstat(manifest_path)
    except FileNotFoundError:
        raise BootstrapError(f"manifest {manifest_path} does not exist") from None
    if stat.S_ISLNK(mf_st.st_mode) or not stat.S_ISREG(mf_st.st_mode):
        raise BootstrapError(f"manifest {manifest_path} must be a regular file")
    mf_mode = stat.S_IMODE(mf_st.st_mode)
    if require_root_owned and mf_st.st_uid != 0:
        raise BootstrapError(f"manifest {manifest_path} must be root-owned")
    if (mf_mode & 0o6022) != 0:
        raise BootstrapError(f"manifest {manifest_path} has unsafe permissions {mf_mode:04o}")
    try:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as err:
        raise BootstrapError(f"manifest {manifest_path} is unreadable or invalid JSON: {err}") from None
    expected_manifest = {
        "schema_version": SCHEMA_VERSION,
        "runner_version": runner_version,
        "platform": runner_platform,
        "tarball_name": tarball_name,
        "tarball_sha256": expected_tarball_sha256,
        "tree_sha256": expected_tree_sha256,
        "bootstrap_sha256": expected_bootstrap_sha256,
        "key_files": dict(sorted(key_files.items())),
    }
    if manifest != expected_manifest:
        raise BootstrapError(
            f"manifest {manifest_path} does not match pinned runner expectations"
        )

    # 5. Verify pristine runner bundle directory and canonical tree digest.
    source_dir = root / "runner" / runner_version
    tree_sha, regular_hashes = compute_tree_audit(source_dir, require_root_owned=require_root_owned)
    for rel, expected_digest in key_files.items():
        actual_digest = regular_hashes.get(rel)
        if actual_digest != expected_digest:
            raise BootstrapError(
                f"runner key file {rel!r} SHA-256 mismatch: expected {expected_digest}, got {actual_digest}"
            )
    if tree_sha != expected_tree_sha256:
        raise BootstrapError(
            f"runner tree SHA-256 mismatch: expected {expected_tree_sha256}, got {tree_sha}"
        )

    return {
        "controller_root": str(root),
        "lock_path": str(lock_dir / "scaleset.lock"),
        "entrypoint": str(entrypoint),
        "runner_source_dir": str(source_dir),
        "manifest": str(manifest_path),
        "runner_version": runner_version,
        "platform": runner_platform,
        "tree_sha256": tree_sha,
        "bootstrap_sha256": ep_sha,
        "verified": True,
    }


def check_agent_config(config_path: Path) -> Dict[str, object]:
    """Read-only audit of Orbit's macOS agent config.json without exposing any secrets."""
    if not config_path.exists():
        raise BootstrapError(f"agent config {config_path} does not exist")
    try:
        cfg = json.loads(config_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as err:
        raise BootstrapError(f"agent config {config_path} is invalid JSON: {err}") from None
    if not isinstance(cfg, dict):
        raise BootstrapError(f"agent config {config_path} must be a JSON object")
    node = cfg.get("node")
    primary_user = cfg.get("primary_user")
    raw_scaleset = cfg.get("ci_scaleset")
    if raw_scaleset is None:
        scaleset: Dict[str, object] = {}
    elif isinstance(raw_scaleset, dict):
        scaleset = raw_scaleset
    else:
        raise BootstrapError("ci_scaleset in agent config must be a JSON object")
    enabled = bool(scaleset.get("enabled", False))
    trusted_host = bool(scaleset.get("trusted_host", False))

    if primary_user == RUNNER_USER:
        raise BootstrapError(f"primary_user must not alias {RUNNER_USER}")

    for field in ("runner_entrypoint", "runner_source_dir", "jobs_root"):
        val = scaleset.get(field)
        if val is not None:
            if not isinstance(val, str) or not val:
                raise BootstrapError(f"ci_scaleset.{field} must be a non-empty string path")
            p = Path(val)
            if (
                not p.is_absolute()
                or is_personal_users_path(p)
                or any(part in (".", "..") for part in p.parts)
            ):
                raise BootstrapError(
                    f"ci_scaleset.{field} ({val}) must be an absolute non-personal canonical path"
                )

    if (enabled or trusted_host) and node != ALLOWED_NODE:
        raise BootstrapError(
            f"native macOS CI opt-in is permitted only on node {ALLOWED_NODE!r} (found {node!r})"
        )

    return {
        "config_path": str(config_path),
        "node": node,
        "primary_user": primary_user,
        "ci_scaleset_enabled": enabled,
        "ci_scaleset_trusted_host": trusted_host,
        "opt_in_active": enabled and trusted_host and node == ALLOWED_NODE,
    }


def _contains_exact_token(haystack: str, needle: str) -> bool:
    start = 0
    while True:
        pos = haystack.find(needle, start)
        if pos == -1:
            return False
        end = pos + len(needle)
        before_ok = pos == 0 or not haystack[pos - 1].isalnum()
        after_ok = end == len(haystack) or not haystack[end].isalnum()
        if before_ok and after_ok:
            return True
        start = end


def classify_launchctl_gui_print(
    uid: int,
    returncode: int,
    stdout: str,
    stderr: str,
) -> Tuple[str, str]:
    """Conservatively classifies `/bin/launchctl print gui/<uid>`.

    On macOS, a missing `gui/<uid>` domain exits 112 with stderr
    `Could not find domain for user gui: <uid>` (some older macOS versions use 113).
    Only returns `("headless", ...)` when returncode is 112 or 113, stdout is empty, and
    stderr explicitly states `"could not find domain for"` naming the exact target UID/domain.
    """
    target = f"gui/{uid}"
    if returncode == 0:
        return ("gui_active", f"launchd domain {target} is active")
    stderr_trimmed = (stderr or "").strip()
    stderr_lower = stderr_trimmed.lower()
    user_gui_token = f"user gui: {uid}"
    slash_gui_token = f"gui/{uid}"
    if (
        returncode in (112, 113)
        and not (stdout or "").strip()
        and "could not find domain for" in stderr_lower
        and (
            _contains_exact_token(stderr_lower, user_gui_token)
            or _contains_exact_token(stderr_lower, slash_gui_token)
        )
    ):
        return ("headless", f"launchd domain {target} absent (rc={returncode})")
    return (
        "unknown",
        f"unable to verify {target} absence (rc={returncode}): {stderr_trimmed or '<empty stderr>'}",
    )


def home_isolation_remedy(
    home_dir: Path,
    runner_user: str = RUNNER_USER,
) -> Dict[str, object]:
    """Returns the least-disruptive reversible macOS ACL remedy for isolating a personal home."""
    acl_spec = f"user:{runner_user} deny list,search"
    home_str = str(home_dir)
    return {
        "home": home_str,
        "acl_spec": acl_spec,
        "inspect_cmd": ["ls", "-led", home_str],
        "apply_cmd": ["/bin/chmod", "+a#", "0", acl_spec, home_str],
        "rollback_cmd": ["/bin/chmod", "-a", acl_spec, home_str],
        "inspect_shell": f"ls -led {home_str}",
        "apply_shell": f'sudo chmod +a# 0 "{acl_spec}" {home_str}',
        "rollback_shell": f'sudo chmod -a "{acl_spec}" {home_str}',
        "verify_shell": (
            "sudo /usr/bin/python3 dev/macos-ci-scaleset/bootstrap.py verify "
            f'--check-account --check-config "{DEFAULT_AGENT_CONFIG}"'
        ),
        "notes": (
            "Adds a single non-recursive user-specific deny list+search ACL at index 0 on the "
            "top-level personal home directory only; preserves 0750 mode bits, existing "
            "`group:everyone deny delete` ACL, and makes zero changes to files inside the home."
        ),
    }


def verify_non_symlink_dir(
    path: Path,
    expected_uid: Optional[int] = None,
) -> os.stat_result:
    """Walks every component of `path` from `/` via `lstat`, refusing symlinks and non-dirs."""
    if not path.is_absolute():
        raise BootstrapError(f"path {path} must be absolute")
    if any(part in (".", "..") for part in path.parts):
        raise BootstrapError(f"path {path} must be canonical without '.' or '..'")
    cur = Path("/")
    st = os.lstat(cur)
    for part in path.parts[1:]:
        cur = cur / part
        try:
            st = os.lstat(cur)
        except FileNotFoundError:
            raise BootstrapError(f"directory {cur} does not exist") from None
        except OSError as err:
            raise BootstrapError(f"lstat {cur} failed: {err}") from None
        if stat.S_ISLNK(st.st_mode):
            raise BootstrapError(f"refusing symlink component {cur}")
        if not stat.S_ISDIR(st.st_mode):
            raise BootstrapError(f"path {cur} is not a directory")
    if expected_uid is not None and st.st_uid != expected_uid:
        raise BootstrapError(
            f"directory {path} is owned by uid {st.st_uid}, expected uid {expected_uid}"
        )
    return st


def _process_group_reader() -> Callable[[], List[int]]:
    """Bind the same process credential query as Orbit Agent before forking."""
    if sys.platform != "darwin":
        return os.getgroups

    # Xcode Python's getgroups$DARWIN_EXTSN reports account memberships even
    # after setgroups. Only the plain libSystem symbol reads the process groups.
    try:
        getgroups = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True).getgroups
    except (AttributeError, OSError) as err:
        raise BootstrapError(
            f"cannot bind plain Darwin getgroups in libSystem ({type(err).__name__})"
        ) from None
    getgroups.argtypes = [ctypes.c_int, ctypes.POINTER(ctypes.c_uint32)]
    getgroups.restype = ctypes.c_int
    groups = (ctypes.c_uint32 * 16)()  # Darwin NGROUPS_MAX

    def read_groups() -> List[int]:
        count = getgroups(len(groups), groups)
        if count < 0:
            raise OSError(ctypes.get_errno(), "getgroups")
        if count > len(groups):
            raise OSError(errno.EOVERFLOW, "getgroups")
        return groups[:count]

    return read_groups


def _drop_probe_identity(uid: int, gid: int, read_groups: Callable[[], List[int]]) -> None:
    step = "chdir(/)"
    try:
        os.chdir("/")  # Do not keep a working directory inside a personal home.
        step = "setgroups"
        os.setgroups([gid])
        step = "setgid"
        os.setgid(gid)
        step = "setuid"
        os.setuid(uid)
        step = "getgroups"
        groups = read_groups()
    except OSError as err:
        raise BootstrapError(f"{step} failed (errno={err.errno})") from None

    for name, actual, expected in (
        ("uid", os.getuid(), uid), ("euid", os.geteuid(), uid),
        ("gid", os.getgid(), gid), ("egid", os.getegid(), gid),
    ):
        if actual != expected:
            raise BootstrapError(f"{name}={actual}, expected {expected}")
    if len(groups) > 1:
        raise BootstrapError(f"getgroups returned {len(groups)} process groups, expected at most one")
    if groups and groups[0] != gid:
        raise BootstrapError(f"getgroups returned gid={groups[0]}, expected {gid}")


def probe_dir_isolated(
    home_dir: Path,
    drop_to: Optional[Tuple[int, int]] = None,
) -> None:
    """Verifies under the actual reduced `(uid, gid)` identity (using the exact same
    `setgroups([gid]) -> setgid(gid) -> setuid(uid)` drop as the native runtime) that `home_dir`
    cannot be listed, traversed, entered, or written.

    Does not rely on mode bits alone and never modifies any file inside `home_dir`.
    Fails closed on any allowed check, unexpected errno, symlink, privilege drop error, or timeout.
    """
    verify_non_symlink_dir(home_dir)
    home_str = str(home_dir)
    probe_child = str(home_dir / ISOLATION_PROBE_CHILD)

    read_groups = _process_group_reader() if drop_to is not None else os.getgroups
    read_fd, write_fd = os.pipe()
    with os.fdopen(read_fd, "rb", buffering=0) as diagnostic:
        try:
            pid = os.fork()
            if pid == 0:
                try:
                    if drop_to is not None:
                        _drop_probe_identity(*drop_to, read_groups)
                    _probe_home_access(home_str, probe_child)
                except BootstrapError as err:
                    # Only bounded syscall names, errno and numeric credential details.
                    os.write(write_fd, str(err).encode("ascii")[:256])
                finally:
                    os._exit(PROBE_EXIT_DROP_FAILED)
        finally:
            os.close(write_fd)

        code = _wait_for_probe(pid, home_dir)
        if code == PROBE_EXIT_DROP_FAILED:
            reason = diagnostic.read(256).decode("ascii") or "unexpected probe failure"
            raise BootstrapError(
                f"cannot verify personal home {home_dir} under reduced runner identity: {reason}"
            )
    if code == PROBE_EXIT_ISOLATED:
        return
    reasons = {
        PROBE_EXIT_LIST_ALLOWED: "reduced runner identity can list directory (open O_RDONLY|O_DIRECTORY succeeded)",
        PROBE_EXIT_LIST_AMBIGUOUS: "ambiguous errno while probing directory listing",
        PROBE_EXIT_TRAVERSE_ALLOWED: "reduced runner identity can traverse directory (lstat penetrated directory)",
        PROBE_EXIT_TRAVERSE_AMBIGUOUS: "ambiguous errno while probing directory traversal",
        PROBE_EXIT_CHDIR_ALLOWED: "reduced runner identity can enter directory (chdir succeeded)",
        PROBE_EXIT_CHDIR_AMBIGUOUS: "ambiguous errno while probing chdir",
        PROBE_EXIT_ACCESS_READ_ALLOWED: "reduced runner identity has effective read access (R_OK)",
        PROBE_EXIT_ACCESS_EXEC_ALLOWED: "reduced runner identity has effective search/execute access (X_OK)",
        PROBE_EXIT_ACCESS_WRITE_ALLOWED: "reduced runner identity has effective write access (W_OK)",
    }
    detail = reasons.get(code, f"unexpected probe exit code {code}")
    if code not in (
        PROBE_EXIT_LIST_ALLOWED, PROBE_EXIT_TRAVERSE_ALLOWED, PROBE_EXIT_CHDIR_ALLOWED,
        PROBE_EXIT_ACCESS_READ_ALLOWED, PROBE_EXIT_ACCESS_EXEC_ALLOWED,
    ):
        raise BootstrapError(f"personal home isolation probe for {home_dir}: {detail}")
    remedy = home_isolation_remedy(home_dir)
    raise BootstrapError(
        f"personal home {home_dir} is not isolated from {RUNNER_USER}: {detail}; "
        f"inspect existing ACLs first. If the deny rule is absent: {remedy['apply_shell']} "
        f"(rollback: {remedy['rollback_shell']})"
    )


def _probe_home_access(home_str: str, probe_child: str) -> None:
    # 1. Directory listing (`list` / read).
    try:
        fd = os.open(
            home_str,
            os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0),
        )
    except OSError as err:
        if err.errno not in (errno.EACCES, errno.EPERM):
            os._exit(PROBE_EXIT_LIST_AMBIGUOUS)
    else:
        os.close(fd)
        os._exit(PROBE_EXIT_LIST_ALLOWED)

    # 2. Directory traversal (`search`) without touching any private file:
    #    ENOENT or success proves kernel traversed into `home_dir`.
    try:
        os.lstat(probe_child)
    except OSError as err:
        if err.errno == errno.ENOENT:
            os._exit(PROBE_EXIT_TRAVERSE_ALLOWED)
        if err.errno not in (errno.EACCES, errno.EPERM):
            os._exit(PROBE_EXIT_TRAVERSE_AMBIGUOUS)
    else:
        os._exit(PROBE_EXIT_TRAVERSE_ALLOWED)

    # 3. Direct directory enter (`chdir` -> `search`).
    try:
        os.chdir(home_str)
    except OSError as err:
        if err.errno not in (errno.EACCES, errno.EPERM):
            os._exit(PROBE_EXIT_CHDIR_AMBIGUOUS)
    else:
        os._exit(PROBE_EXIT_CHDIR_ALLOWED)

    # 4. Effective access(2) checks (catches write-only or ACL discrepancies).
    if os.access(home_str, os.R_OK):
        os._exit(PROBE_EXIT_ACCESS_READ_ALLOWED)
    if os.access(home_str, os.X_OK):
        os._exit(PROBE_EXIT_ACCESS_EXEC_ALLOWED)
    if os.access(home_str, os.W_OK):
        os._exit(PROBE_EXIT_ACCESS_WRITE_ALLOWED)

    os._exit(PROBE_EXIT_ISOLATED)


def _wait_for_probe(pid: int, home_dir: Path) -> int:
    deadline = time.monotonic() + ISOLATION_PROBE_TIMEOUT_SECS
    status = None
    while True:
        waited, raw_status = os.waitpid(pid, os.WNOHANG)
        if waited == pid:
            status = raw_status
            break
        if time.monotonic() >= deadline:
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass
            try:
                os.waitpid(pid, 0)
            except OSError:
                pass
            raise BootstrapError(f"personal home isolation probe for {home_dir} timed out")
        time.sleep(0.005)

    if not os.WIFEXITED(status):
        raise BootstrapError(
            f"personal home isolation probe for {home_dir} terminated abnormally (status={status})"
        )
    return os.WEXITSTATUS(status)


def collect_personal_homes(
    runner_uid: int,
    runner_home: Path,
    primary_user_account: Optional[Tuple[str, int, Path]] = None,
    users_root: Path = Path("/Users"),
    require_users_root: bool = False,
) -> List[Path]:
    """Collects personal home directories (`primary_user` + non-root, non-runner dirs under `/Users`)."""
    targets: set[Path] = set()
    if primary_user_account is not None:
        primary_name, primary_uid, primary_home = primary_user_account
        if primary_name == RUNNER_USER or primary_uid == runner_uid:
            raise BootstrapError(
                f"primary_user {primary_name!r} (uid {primary_uid}) must be distinct from {RUNNER_USER} (uid {runner_uid})"
            )
        if primary_uid == 0:
            raise BootstrapError("primary_user must not be root (uid 0)")
        if primary_home == runner_home:
            raise BootstrapError(
                f"primary_user {primary_name!r} home {primary_home} must not equal {RUNNER_USER} home"
            )
        verify_non_symlink_dir(primary_home, expected_uid=primary_uid)
        targets.add(primary_home)

    if users_root.exists() or users_root.is_symlink():
        verify_non_symlink_dir(users_root)
        try:
            names = sorted(os.listdir(users_root))
        except OSError as err:
            raise BootstrapError(f"cannot enumerate personal homes under {users_root}: {err}") from None
        for name in names:
            candidate = users_root / name
            try:
                st = os.lstat(candidate)
            except OSError as err:
                raise BootstrapError(f"lstat {candidate} failed: {err}") from None
            if not stat.S_ISDIR(st.st_mode):
                continue
            if st.st_uid == 0 or st.st_uid == runner_uid:
                continue
            if candidate == runner_home:
                continue
            targets.add(candidate)
    elif require_users_root:
        raise BootstrapError(f"{users_root} does not exist; personal home isolation ambiguous")

    return sorted(targets)


def _acl_output_has_deny_list_search(ls_led_output: str, runner_user: str = RUNNER_USER) -> bool:
    """Checks `ls -led <dir>` output for an explicit `user:<runner_user> deny list,search` ACE."""
    for line in (ls_led_output or "").splitlines():
        normalized = " ".join(line.strip().lower().split())
        if f"user:{runner_user.lower()} deny " in normalized:
            perms_part = normalized.split(" deny ", 1)[1]
            perms = {p.strip() for p in perms_part.replace(" ", ",").split(",") if p.strip()}
            if "list" in perms and "search" in perms:
                return True
    return False


def isolate_home_acl(
    home_dir: Path,
    mode: str = "plan",
    runner_user: str = RUNNER_USER,
    drop_to: Optional[Tuple[int, int]] = None,
    run_cmd: Optional[Callable[[Sequence[str]], subprocess.CompletedProcess[str]]] = None,
    probe_fn: Optional[Callable[[Path, Optional[Tuple[int, int]]], None]] = None,
    allow_non_darwin: bool = False,
) -> Dict[str, object]:
    """Explicit least-disruptive reversible operator helper for isolating a personal home via
    a single non-recursive macOS ACL (`user:ci-runner deny list,search`) with verification and
    rollback. Never mutates files inside `home_dir` or broad POSIX mode bits.
    """
    if mode not in ("plan", "apply", "rollback"):
        raise BootstrapError(f"unsupported isolate-home mode {mode!r}")
    verify_non_symlink_dir(home_dir)
    if home_dir in (Path("/"), Path("/Users"), Path("/Users/Shared"), Path(f"/Users/{runner_user}")):
        raise BootstrapError(f"refusing to modify ACL on protected/runner directory {home_dir}")

    remedy = home_isolation_remedy(home_dir, runner_user=runner_user)
    if mode == "plan":
        return {"mode": "plan", **remedy}

    if not allow_non_darwin:
        if platform.system() != "Darwin":
            raise BootstrapError(
                f"isolate-home {mode} requires macOS (found {platform.system()})"
            )
        if os.geteuid() != 0:
            raise BootstrapError(f"isolate-home {mode} must run as root (euid 0)")

    exec_cmd = run_cmd or (
        lambda cmd: subprocess.run(
            list(cmd),
            capture_output=True,
            text=True,
            check=False,
        )
    )
    verify_probe = probe_fn or probe_dir_isolated

    before = exec_cmd(["/bin/ls", "-led", str(home_dir)])
    if before.returncode != 0:
        raise BootstrapError(
            f"ls -led {home_dir} failed (rc={before.returncode}): {(before.stderr or '').strip()}"
        )
    already_present = _acl_output_has_deny_list_search(before.stdout, runner_user=runner_user)

    if mode == "apply":
        applied = False
        if not already_present:
            res = exec_cmd(remedy["apply_cmd"])
            if res.returncode != 0:
                raise BootstrapError(
                    f"failed to apply ACL to {home_dir} (rc={res.returncode}): {(res.stderr or '').strip()}"
                )
            applied = True
        after = exec_cmd(["/bin/ls", "-led", str(home_dir)])
        if after.returncode != 0:
            raise BootstrapError(
                f"post-apply ls -led {home_dir} failed (rc={after.returncode}): {(after.stderr or '').strip()}"
            )
        if not _acl_output_has_deny_list_search(after.stdout, runner_user=runner_user):
            raise BootstrapError(
                f"post-apply ACL verification failed: expected '{remedy['acl_spec']}' on {home_dir}"
            )
        if drop_to is None and not allow_non_darwin:
            try:
                pw = pwd.getpwnam(runner_user)
            except KeyError:
                raise BootstrapError(
                    f"dedicated runner account {runner_user!r} does not exist"
                ) from None
            drop_to = (pw.pw_uid, pw.pw_gid)
        verify_probe(home_dir, drop_to)
        return {
            "mode": "apply",
            "home": str(home_dir),
            "acl_spec": remedy["acl_spec"],
            "applied": applied,
            "already_present": already_present,
            "verified_isolated": True,
            "rollback_shell": remedy["rollback_shell"],
            "acl_after": after.stdout.strip(),
        }

    # mode == "rollback"
    rolled_back = False
    if already_present:
        res = exec_cmd(remedy["rollback_cmd"])
        if res.returncode != 0:
            raise BootstrapError(
                f"failed to roll back ACL on {home_dir} (rc={res.returncode}): {(res.stderr or '').strip()}"
            )
        rolled_back = True
    after = exec_cmd(["/bin/ls", "-led", str(home_dir)])
    if after.returncode != 0:
        raise BootstrapError(
            f"post-rollback ls -led {home_dir} failed (rc={after.returncode}): {(after.stderr or '').strip()}"
        )
    if _acl_output_has_deny_list_search(after.stdout, runner_user=runner_user):
        raise BootstrapError(
            f"post-rollback ACL verification failed: '{remedy['acl_spec']}' is still present on {home_dir}"
        )
    return {
        "mode": "rollback",
        "home": str(home_dir),
        "acl_spec": remedy["acl_spec"],
        "rolled_back": rolled_back,
        "was_present": already_present,
        "acl_after": after.stdout.strip(),
    }


def inspect_quarantine_state(
    state_dir: Path,
    controller_root: Path = Path(CONTROLLER_ROOT),
) -> Dict[str, object]:
    """Read-only inspection of durable native macOS CI slot records and leftover job dirs."""
    slots_dir = state_dir / "scaleset" / "slots"
    jobs_root = controller_root / "jobs"
    slots_report: Dict[str, Dict[str, object]] = {}
    quarantined_slots: List[str] = []

    for label in ("slot-0", "slot-1"):
        slot_file = slots_dir / f"{label}.json"
        slot_jobs_dir = jobs_root / label
        leftovers: List[str] = []
        if slot_jobs_dir.is_dir() and not slot_jobs_dir.is_symlink():
            try:
                leftovers = sorted(os.listdir(slot_jobs_dir))
            except OSError as err:
                leftovers = [f"<unreadable: {err}>"]

        if not slot_file.exists():
            slots_report[label] = {
                "state": "free",
                "slot_file": str(slot_file),
                "leftover_job_entries": leftovers,
            }
            continue

        try:
            raw = json.loads(slot_file.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as err:
            quarantined_slots.append(label)
            slots_report[label] = {
                "state": "corrupt",
                "slot_file": str(slot_file),
                "reason": f"corrupt durable slot state: {err}",
                "leftover_job_entries": leftovers,
            }
            continue

        state_name = raw.get("state", "unknown") if isinstance(raw, dict) else "corrupt"
        if state_name in ("quarantined", "starting", "corrupt"):
            quarantined_slots.append(label)
        slots_report[label] = {
            "state": state_name,
            "slot_file": str(slot_file),
            "record": raw,
            "leftover_job_entries": leftovers,
        }

    return {
        "state_dir": str(state_dir),
        "controller_root": str(controller_root),
        "slots": slots_report,
        "quarantined_slots": quarantined_slots,
        "safe_recovery": OPERATOR_QUARANTINE_RECOVERY_HINT,
    }


def check_runner_account_and_session(
    primary_user: Optional[str] = None,
    require_root: bool = True,
    users_root: Path = Path("/Users"),
) -> Dict[str, object]:
    """Read-only audit of `ci-runner` UID 503 account, headless state, and effective personal home
    isolation under the actual reduced execution identity."""
    try:
        pw = pwd.getpwnam(RUNNER_USER)
    except KeyError:
        raise BootstrapError(f"dedicated runner account {RUNNER_USER!r} does not exist") from None

    if pw.pw_uid != RUNNER_UID:
        raise BootstrapError(
            f"{RUNNER_USER} must have uid {RUNNER_UID} (found uid {pw.pw_uid})"
        )
    if pw.pw_gid == 0:
        raise BootstrapError(f"{RUNNER_USER} primary gid must not be 0 (wheel/root)")

    privileged_gids = {0}
    if platform.system() == "Darwin":
        privileged_gids.add(80)
    for name in ("wheel", "admin", "sudo"):
        try:
            privileged_gids.add(grp.getgrnam(name).gr_gid)
        except KeyError:
            pass

    member_gids = {pw.pw_gid}
    for g in grp.getgrall():
        if RUNNER_USER in g.gr_mem:
            member_gids.add(g.gr_gid)
    overlap = sorted(member_gids & privileged_gids)
    if overlap:
        raise BootstrapError(
            f"{RUNNER_USER} must not belong to privileged groups (found gids {overlap})"
        )

    primary_account: Optional[Tuple[str, int, Path]] = None
    if primary_user is not None:
        try:
            primary_pw = pwd.getpwnam(primary_user)
        except KeyError:
            raise BootstrapError(
                f"configured primary_user {primary_user!r} does not exist"
            ) from None
        primary_account = (primary_pw.pw_name, primary_pw.pw_uid, Path(primary_pw.pw_dir))

    session_info: Dict[str, object] = {"runner_headless": True}
    if platform.system() == "Darwin":
        console_uid = os.stat("/dev/console").st_uid
        session_info["console_uid"] = console_uid
        if console_uid == RUNNER_UID:
            raise BootstrapError(
                f"{RUNNER_USER} (uid {RUNNER_UID}) currently owns /dev/console; runner account must remain headless"
            )
        proc = subprocess.run(
            ["/bin/launchctl", "print", f"gui/{RUNNER_UID}"],
            capture_output=True,
            text=True,
            check=False,
        )
        state_kind, detail = classify_launchctl_gui_print(
            RUNNER_UID,
            proc.returncode,
            proc.stdout or "",
            proc.stderr or "",
        )
        if state_kind == "gui_active":
            raise BootstrapError(
                f"{detail}; runner account must remain headless"
            )
        if state_kind != "headless":
            raise BootstrapError(detail)
        session_info["launchctl_gui_detail"] = detail

    if require_root and os.geteuid() != 0:
        raise BootstrapError(
            "root (euid 0) is required to verify effective personal home isolation under reduced ci-runner identity"
        )

    personal_homes = collect_personal_homes(
        runner_uid=pw.pw_uid,
        runner_home=Path(pw.pw_dir),
        primary_user_account=primary_account,
        users_root=users_root,
        require_users_root=(platform.system() == "Darwin" and users_root == Path("/Users")),
    )
    drop_to = (pw.pw_uid, pw.pw_gid) if require_root else None
    for home in personal_homes:
        probe_dir_isolated(home, drop_to=drop_to)

    return {
        "username": pw.pw_name,
        "uid": pw.pw_uid,
        "gid": pw.pw_gid,
        "home": pw.pw_dir,
        "personal_homes_isolated": [str(h) for h in personal_homes],
        **session_info,
    }


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(
        description="Install or verify Orbit's pinned native macOS ARM64 Scale Set runner (2.339.0)."
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_install = sub.add_parser(
        "install",
        help="Install pinned pristine runner 2.339.0 and auditable bootstrap into root-owned controller tree.",
    )
    p_install.add_argument("--root", type=Path, default=Path(CONTROLLER_ROOT))
    p_install.add_argument(
        "--bootstrap",
        type=Path,
        default=Path(__file__).resolve().parent / "orbit-ci-macos-bootstrap",
    )
    p_install.add_argument(
        "--tarball",
        type=Path,
        default=None,
        help="Optional local path to actions-runner-osx-arm64-2.339.0.tar.gz (still SHA-256 verified).",
    )
    p_install.add_argument(
        "--fixture-mode",
        action="store_true",
        help=argparse.SUPPRESS,
    )

    p_verify = sub.add_parser(
        "verify",
        help="Read-only verification of the installed controller, bootstrap, manifest and runner. "
        "Use --verify as shorthand for verify --check-account.",
    )
    p_verify.add_argument("--root", type=Path, default=Path(CONTROLLER_ROOT))
    p_verify.add_argument(
        "--check-config",
        type=Path,
        default=None,
        help=f"Also verify macOS agent config.json (e.g. {DEFAULT_AGENT_CONFIG}).",
    )
    p_verify.add_argument(
        "--check-account",
        action="store_true",
        help="Also verify dedicated ci-runner UID 503 account, headless state, and effective personal home isolation.",
    )
    p_verify.add_argument(
        "--primary-user",
        type=str,
        default=None,
        help="Optional personal primary_user name to verify home isolation against (defaults to primary_user from --check-config plus /Users scan).",
    )
    p_verify.add_argument(
        "--check-state",
        type=Path,
        default=None,
        help=f"Also inspect durable slot quarantine state under state_dir (e.g. {DEFAULT_AGENT_STATE_DIR}).",
    )
    p_verify.add_argument(
        "--no-root-check",
        action="store_true",
        help=argparse.SUPPRESS,
    )

    p_cfg = sub.add_parser(
        "check-config",
        help="Read-only audit of Orbit macOS agent config.json opt-in settings.",
    )
    p_cfg.add_argument("--config", type=Path, default=Path(DEFAULT_AGENT_CONFIG))

    p_iso = sub.add_parser(
        "isolate-home",
        help="Show plan (default), apply, or roll back the least-disruptive reversible deny list+search ACL for ci-runner on a personal home directory.",
    )
    p_iso.add_argument(
        "--home",
        type=Path,
        required=True,
        help="Absolute path to the personal home directory (e.g. /Users/nckrtl).",
    )
    p_iso.add_argument(
        "--mode",
        choices=("plan", "apply", "rollback"),
        default="plan",
        help="Action mode: plan (read-only default), apply, or rollback.",
    )

    p_qstat = sub.add_parser(
        "quarantine-status",
        help="Read-only inspection of durable native macOS CI slot records and safe recovery steps.",
    )
    p_qstat.add_argument(
        "--state-dir",
        type=Path,
        default=Path(DEFAULT_AGENT_STATE_DIR),
    )
    p_qstat.add_argument("--root", type=Path, default=Path(CONTROLLER_ROOT))

    # A standalone --verify always includes the reduced-identity account probe.
    args_in = sys.argv[1:] if argv is None else argv
    if args_in[:1] == ["--verify"]:
        args_in = ["verify", "--check-account", *args_in[1:]]
    args = parser.parse_args(args_in)
    try:
        if args.command == "install":
            manifest_path = install_runner(
                root=args.root,
                bootstrap_src=args.bootstrap,
                tarball_path=args.tarball,
                fixture_mode=args.fixture_mode,
            )
            result = verify_install(
                root=args.root,
                require_root_owned=not args.fixture_mode,
            )
            result["manifest_written"] = str(manifest_path)
            print(json.dumps(result, indent=2, sort_keys=True))
            return 0

        if args.command == "verify":
            out: Dict[str, object] = {
                "install": verify_install(
                    root=args.root,
                    require_root_owned=not args.no_root_check,
                )
            }
            cfg_primary_user: Optional[str] = None
            if args.check_config is not None:
                cfg_report = check_agent_config(args.check_config)
                out["config"] = cfg_report
                raw_primary = cfg_report.get("primary_user")
                if isinstance(raw_primary, str) and raw_primary:
                    cfg_primary_user = raw_primary
            if args.check_account:
                out["account"] = check_runner_account_and_session(
                    primary_user=args.primary_user or cfg_primary_user,
                    require_root=not args.no_root_check,
                )
            if args.check_state is not None:
                out["quarantine_status"] = inspect_quarantine_state(
                    state_dir=args.check_state,
                    controller_root=args.root,
                )
            print(json.dumps(out, indent=2, sort_keys=True))
            return 0

        if args.command == "check-config":
            out = check_agent_config(args.config)
            print(json.dumps(out, indent=2, sort_keys=True))
            return 0

        if args.command == "isolate-home":
            out = isolate_home_acl(home_dir=args.home, mode=args.mode)
            print(json.dumps(out, indent=2, sort_keys=True))
            return 0

        if args.command == "quarantine-status":
            out = inspect_quarantine_state(
                state_dir=args.state_dir,
                controller_root=args.root,
            )
            print(json.dumps(out, indent=2, sort_keys=True))
            return 0
    except BootstrapError as err:
        print(f"error: {err}", file=sys.stderr)
        return 1
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
