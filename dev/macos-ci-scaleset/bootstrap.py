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
import grp
import hashlib
import json
import os
import platform
import pwd
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
from pathlib import Path
from typing import Dict, List, Optional, Tuple

SCHEMA_VERSION = 1
ALLOWED_NODE = "nick"
RUNNER_USER = "ci-runner"
RUNNER_UID = 503
CONTROLLER_ROOT = "/opt/orbit-ci"
DEFAULT_AGENT_CONFIG = "/Library/Application Support/Orbit/agent/config.json"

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


def check_runner_account_and_session() -> Dict[str, object]:
    """Read-only audit of `ci-runner` UID 503 account and headless state."""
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
        if proc.returncode == 0:
            raise BootstrapError(
                f"launchd domain gui/{RUNNER_UID} is active; runner account must remain headless"
            )
        stderr_lower = (proc.stderr or "").lower()
        if proc.returncode != 113 and "could not find domain" not in stderr_lower:
            raise BootstrapError(
                f"unable to verify gui/{RUNNER_UID} absence (rc={proc.returncode}): {proc.stderr.strip()}"
            )

    return {
        "username": pw.pw_name,
        "uid": pw.pw_uid,
        "gid": pw.pw_gid,
        "home": pw.pw_dir,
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
        help="Read-only verification of installed controller location, bootstrap, manifest, and pristine runner.",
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
        help="Also verify dedicated ci-runner UID 503 account and headless state.",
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

    args = parser.parse_args(argv)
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
            if args.check_config is not None:
                out["config"] = check_agent_config(args.check_config)
            if args.check_account:
                out["account"] = check_runner_account_and_session()
            print(json.dumps(out, indent=2, sort_keys=True))
            return 0

        if args.command == "check-config":
            out = check_agent_config(args.config)
            print(json.dumps(out, indent=2, sort_keys=True))
            return 0
    except BootstrapError as err:
        print(f"error: {err}", file=sys.stderr)
        return 1
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
