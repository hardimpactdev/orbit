#!/usr/bin/env python3
"""Strict macOS Developer ID Application signature verifier for Darwin Technician (`orbit-agent`).

Enforces the exact signing policy from `crates/proto/src/macos_signing.rs` and
`crates/agent-tools/src/agent_install/macos_signature.rs`:
- Regular non-symlink executable file (with optional exact SHA-256 verification)
- `codesign --verify --strict --verbose=2 --test-requirement =<designated_requirement>`
- `codesign -dvv` (rejects ad-hoc signatures and requires exact `Identifier`,
  matching `TeamIdentifier`, hardened runtime on every code directory, secure `Timestamp`,
  and the 3-certificate Apple Developer ID Application authority chain)
- `codesign -d -r-` (embedded designated requirement matches the approved canonical requirement)
- `codesign -d --entitlements - --xml` (zero entitlements)
"""

from __future__ import annotations

import argparse
import hashlib
import hmac
import os
import re
import stat
import subprocess
import sys
import threading
from typing import Callable, List, Optional, Sequence

CODESIGN_PATH = "/usr/bin/codesign"
EXPECTED_IDENTIFIER = "dev.hardimpact.orbit-agent"
DEVELOPER_ID_CA_OID = "1.2.840.113635.100.6.2.6"
DEVELOPER_ID_APPLICATION_OID = "1.2.840.113635.100.6.1.13"
TEAM_ID_ENV_VAR = "ORBIT_APPLE_TEAM_ID"

COMMAND_TIMEOUT_SECS = 30.0
OUTPUT_LIMIT_BYTES = 64 * 1024
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
TEAM_ID_RE = re.compile(r"^[A-Z0-9]{10}$")
PLAIN_TOKEN_RE = re.compile(r"^[A-Za-z0-9.-]+$")


def validate_team_id(team_id: Optional[str]) -> str:
    resolved = (team_id or "").strip()
    if not resolved:
        raise SignatureError(
            f"trusted Apple Team ID is required (pass --team-id or set {TEAM_ID_ENV_VAR})"
        )
    if not TEAM_ID_RE.match(resolved):
        raise SignatureError(
            "trusted Apple Team ID must be 10 uppercase ASCII alphanumeric characters ([A-Z0-9]{10})"
        )
    return resolved


def designated_requirement_for(identifier: str, team_id: str) -> str:
    team = validate_team_id(team_id)
    return (
        'anchor apple generic and identifier "'
        + identifier
        + '" and certificate 1[field.'
        + DEVELOPER_ID_CA_OID
        + "] exists and certificate leaf[field."
        + DEVELOPER_ID_APPLICATION_OID
        + '] exists and certificate leaf[subject.OU] = "'
        + team
        + '"'
    )


class SignatureError(Exception):
    """Fail-closed error for rejected Technician binaries or signatures."""


class CodesignOutput:
    def __init__(
        self,
        success: bool,
        code: Optional[int],
        stdout: str,
        stderr: str,
    ) -> None:
        self.success = success
        self.code = code
        self.stdout = stdout
        self.stderr = stderr


Runner = Callable[[Sequence[str]], CodesignOutput]


def validate_sha256_hex(digest: str) -> str:
    if not SHA256_RE.match(digest):
        raise SignatureError("expected SHA-256 must be 64 lowercase hexadecimal characters")
    if len(set(digest)) == 1:
        raise SignatureError("expected SHA-256 must not be a uniform placeholder digest")
    return digest


def sha256_regular_file(path: str) -> str:
    try:
        st = os.lstat(path)
    except OSError as exc:
        raise SignatureError(f"orbit-agent binary is missing or unreadable: {exc.strerror}") from exc
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
        raise SignatureError("orbit-agent binary must be a regular file, not a symlink or directory")

    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(path, flags)
    except OSError as exc:
        raise SignatureError(f"orbit-agent binary could not be opened safely: {exc.strerror}") from exc

    hasher = hashlib.sha256()
    try:
        fst = os.fstat(fd)
        if not stat.S_ISREG(fst.st_mode):
            raise SignatureError("orbit-agent binary must be a regular file")
        while True:
            chunk = os.read(fd, 64 * 1024)
            if not chunk:
                break
            hasher.update(chunk)
    finally:
        os.close(fd)
    return hasher.hexdigest()


def run_codesign(
    args: Sequence[str],
    codesign_path: str = CODESIGN_PATH,
    timeout_secs: float = COMMAND_TIMEOUT_SECS,
    output_limit: int = OUTPUT_LIMIT_BYTES,
) -> CodesignOutput:
    if not os.path.isabs(codesign_path):
        raise SignatureError("codesign executable path must be absolute")
    try:
        proc = subprocess.Popen(
            [codesign_path, *args],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
    except OSError as exc:
        raise SignatureError(f"codesign could not run: {exc.strerror or exc}") from exc

    assert proc.stdout is not None
    assert proc.stderr is not None

    stdout_chunks: List[bytes] = []
    stderr_chunks: List[bytes] = []
    overflowed = threading.Event()

    def drain(stream, target: List[bytes]) -> None:
        total = 0
        try:
            while True:
                chunk = stream.read(4096)
                if not chunk:
                    break
                total += len(chunk)
                if total > output_limit:
                    overflowed.set()
                    try:
                        proc.kill()
                    except OSError:
                        pass
                    break
                target.append(chunk)
        finally:
            try:
                stream.close()
            except OSError:
                pass

    t_out = threading.Thread(target=drain, args=(proc.stdout, stdout_chunks), daemon=True)
    t_err = threading.Thread(target=drain, args=(proc.stderr, stderr_chunks), daemon=True)
    t_out.start()
    t_err.start()

    try:
        returncode = proc.wait(timeout=timeout_secs)
    except subprocess.TimeoutExpired as exc:
        try:
            proc.kill()
        except OSError:
            pass
        proc.wait()
        t_out.join(timeout=2.0)
        t_err.join(timeout=2.0)
        raise SignatureError("codesign timed out") from exc

    t_out.join(timeout=2.0)
    t_err.join(timeout=2.0)

    if overflowed.is_set():
        raise SignatureError("codesign output exceeded safety limit")

    code = returncode if returncode >= 0 else None
    return CodesignOutput(
        success=(returncode == 0),
        code=code,
        stdout=b"".join(stdout_chunks).decode("utf-8", errors="replace"),
        stderr=b"".join(stderr_chunks).decode("utf-8", errors="replace"),
    )


def _run_checked(runner: Runner, args: Sequence[str], step: str) -> CodesignOutput:
    out = runner(args)
    if out.success:
        return out
    code_label = "signal" if out.code is None else str(out.code)
    # Never echo raw codesign stdout/stderr into errors or logs.
    raise SignatureError(f"{step} refused orbit-agent (exit status {code_label})")


def has_codesign_flag(line: str, wanted: str) -> bool:
    idx = line.find("flags=0x")
    if idx < 0:
        return False
    rest = line[idx + len("flags=0x") :]
    hex_len = 0
    while hex_len < len(rest) and rest[hex_len] in "0123456789abcdefABCDEF":
        hex_len += 1
    if hex_len == 0:
        return False
    after_hex = rest[hex_len:]
    if not after_hex.startswith("("):
        return False
    close_idx = after_hex.find(")")
    if close_idx < 0:
        return False
    inner = after_hex[1:close_idx]
    return any(flag.strip() == wanted for flag in inner.split(","))


def verify_signature_details(
    details: str,
    expected_identifier: str = EXPECTED_IDENTIFIER,
    trusted_team_id: Optional[str] = None,
) -> None:
    team_id = validate_team_id(trusted_team_id)
    identifiers: List[str] = []
    teams: List[str] = []
    authorities: List[str] = []
    timestamps: List[str] = []
    code_directories = 0
    all_code_directories_have_runtime = True
    is_adhoc = False

    for raw in details.splitlines():
        line = raw.strip()
        if line.startswith("Identifier="):
            identifiers.append(line[len("Identifier=") :])
        elif line.startswith("TeamIdentifier="):
            teams.append(line[len("TeamIdentifier=") :])
        elif line.startswith("Authority="):
            authorities.append(line[len("Authority=") :])
        elif line == "Signature=adhoc":
            is_adhoc = True
        elif line.startswith("Timestamp="):
            timestamps.append(line[len("Timestamp=") :].strip())
        elif line.startswith("CodeDirectory "):
            code_directories += 1
            if has_codesign_flag(line, "adhoc"):
                is_adhoc = True
            if not has_codesign_flag(line, "runtime"):
                all_code_directories_have_runtime = False

    if is_adhoc:
        raise SignatureError(
            "orbit-agent signature is ad-hoc; Developer ID Application signature is required"
        )
    if len(identifiers) != 1 or identifiers[0] != expected_identifier:
        raise SignatureError(
            f"orbit-agent signature Identifier did not match expected {expected_identifier}"
        )
    if len(teams) != 1 or teams[0] != team_id:
        raise SignatureError(
            f"orbit-agent signature TeamIdentifier did not match trusted team {team_id}"
        )
    if code_directories == 0 or not all_code_directories_have_runtime:
        raise SignatureError("orbit-agent signature does not enable hardened runtime")
    if len(timestamps) != 1 or not timestamps[0] or timestamps[0].lower() == "none":
        raise SignatureError("orbit-agent signature does not carry a secure timestamp")

    leaf_prefix = "Developer ID Application: "
    leaf_suffix = f" ({team_id})"
    leaf_ok = (
        len(authorities) >= 1
        and authorities[0].startswith(leaf_prefix)
        and authorities[0].endswith(leaf_suffix)
        and bool(authorities[0][len(leaf_prefix) : -len(leaf_suffix)].strip())
    )
    if (
        len(authorities) != 3
        or not leaf_ok
        or authorities[1] != "Developer ID Certification Authority"
        or authorities[2] != "Apple Root CA"
    ):
        raise SignatureError(
            "orbit-agent signature has an unexpected authority chain "
            f"(expected Apple Developer ID Application chain for team {team_id})"
        )


def canonical_requirement(text: str) -> str:
    # Normalize `/* exists */` comments printed by `codesign -d -r-` back to `exists`.
    parts: List[str] = []
    rest = text
    while True:
        start = rest.find("/*")
        if start < 0:
            parts.append(rest)
            break
        parts.append(rest[:start])
        after = rest[start + 2 :]
        end = after.find("*/")
        if end < 0:
            parts.append(rest[start:])
            break
        inside = after[:end].strip()
        if inside == "exists":
            parts.append("exists")
        else:
            parts.append("/*" + after[:end] + "*/")
        rest = after[end + 2 :]
    normalized = "".join(parts)

    # Strip quotes around plain `[A-Za-z0-9.-]+` tokens.
    out: List[str] = []
    i = 0
    n = len(normalized)
    while i < n:
        if normalized[i] == '"':
            end_quote = normalized.find('"', i + 1)
            if end_quote >= 0:
                token = normalized[i + 1 : end_quote]
                if token and PLAIN_TOKEN_RE.match(token):
                    out.append(token)
                    i = end_quote + 1
                    continue
        out.append(normalized[i])
        i += 1
    return " ".join("".join(out).split())


def verify_designated_requirement(
    output: str,
    expected: str,
) -> None:
    lines: List[str] = []
    for raw in output.splitlines():
        trimmed = raw.strip()
        if trimmed.startswith("designated => "):
            lines.append(trimmed[len("designated => ") :])
    if len(lines) != 1:
        raise SignatureError(
            f"orbit-agent expected one designated requirement, found {len(lines)}"
        )
    if canonical_requirement(lines[0]) != canonical_requirement(expected):
        raise SignatureError(
            "orbit-agent embedded designated requirement did not match approved Developer ID requirement"
        )


def verify_no_entitlements(stdout: str) -> None:
    text = stdout.lstrip("\ufeff").strip()
    if not text:
        return
    if "<key>" in text:
        raise SignatureError(
            "orbit-agent signature carries entitlements outside policy (expected none)"
        )
    plist_pos = text.find("<plist")
    if plist_pos < 0:
        raise SignatureError("orbit-agent entitlements output is not an empty property list")
    after_open = text[plist_pos:]
    tag_end = after_open.find(">")
    if tag_end < 0:
        raise SignatureError("orbit-agent malformed entitlements property list")
    close_pos = after_open.rfind("</plist>")
    if close_pos < 0 or close_pos < tag_end + 1:
        raise SignatureError("orbit-agent unclosed entitlements property list")
    if after_open[close_pos + len("</plist>") :].strip():
        raise SignatureError("orbit-agent entitlements property list has trailing content")
    inner = after_open[tag_end + 1 : close_pos]
    collapsed = "".join(ch for ch in inner if not ch.isspace())
    if collapsed not in ("<dict/>", "<dict></dict>"):
        raise SignatureError("orbit-agent entitlements property list is not empty")


def verify_binary(
    binary_path: str,
    expected_sha256: Optional[str] = None,
    codesign_path: str = CODESIGN_PATH,
    runner: Optional[Runner] = None,
    team_id: Optional[str] = None,
) -> str:
    resolved_team_id = validate_team_id(
        team_id if team_id is not None else os.environ.get(TEAM_ID_ENV_VAR)
    )
    expected_req = designated_requirement_for(EXPECTED_IDENTIFIER, resolved_team_id)

    actual_sha256 = sha256_regular_file(binary_path)
    if expected_sha256 is not None:
        normalized_expected = validate_sha256_hex(expected_sha256)
        if not hmac.compare_digest(actual_sha256, normalized_expected):
            raise SignatureError(
                "orbit-agent SHA-256 did not match expected signed executable digest "
                f"(expected {normalized_expected}, got {actual_sha256})"
            )

    exec_runner: Runner = runner or (lambda args: run_codesign(args, codesign_path=codesign_path))
    test_req = "=" + expected_req

    # 1. Cryptographically verify signature integrity, Apple anchor, Developer ID CA intermediate
    #    OID, Developer ID Application leaf OID, trusted team, and exact identifier.
    _run_checked(
        exec_runner,
        [
            "--verify",
            "--strict",
            "--verbose=2",
            "--test-requirement",
            test_req,
            binary_path,
        ],
        "codesign --verify --strict",
    )

    # 2. Inspect signature metadata: reject ad-hoc signatures and require exact Identifier,
    #    TeamIdentifier, hardened runtime, secure timestamp, and 3-cert Apple Developer ID chain.
    details = _run_checked(exec_runner, ["-dvv", binary_path], "codesign -dvv")
    verify_signature_details(
        f"{details.stdout}\n{details.stderr}",
        EXPECTED_IDENTIFIER,
        trusted_team_id=resolved_team_id,
    )

    # 3. Verify the embedded designated requirement matches the approved canonical requirement.
    req = _run_checked(exec_runner, ["-d", "-r-", binary_path], "codesign -d -r-")
    verify_designated_requirement(f"{req.stdout}\n{req.stderr}", expected_req)

    # 4. Verify zero entitlements are embedded in the binary.
    ent = _run_checked(
        exec_runner,
        ["-d", "--entitlements", "-", "--xml", binary_path],
        "codesign -d --entitlements - --xml",
    )
    verify_no_entitlements(ent.stdout)

    return actual_sha256


def parse_args(argv: Sequence[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Verify that a Darwin Technician orbit-agent binary satisfies Orbit's Developer ID signing policy."
    )
    parser.add_argument(
        "--team-id",
        default=None,
        help=f"Required 10-character Apple Developer Team ID (or set {TEAM_ID_ENV_VAR}).",
    )
    parser.add_argument(
        "--expected-sha256",
        help="Optional 64-character lowercase hex SHA-256 digest of the signed executable.",
    )
    parser.add_argument(
        "--codesign",
        default=CODESIGN_PATH,
        help=f"Absolute path to codesign executable (default: {CODESIGN_PATH}).",
    )
    parser.add_argument("binary", help="Path to the orbit-agent executable to verify.")
    return parser.parse_args(argv)


def main(argv: Sequence[str]) -> int:
    args = parse_args(argv)
    try:
        verify_binary(
            binary_path=args.binary,
            expected_sha256=args.expected_sha256,
            codesign_path=args.codesign,
            team_id=args.team_id,
        )
    except SignatureError as exc:
        print(f"verify-agent-signature: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
