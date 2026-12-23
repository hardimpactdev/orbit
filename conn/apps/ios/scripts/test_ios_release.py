"""Offline unit and integration tests for ios_release.py using fake Apple tools and fixtures.

Runs automatically in CI via:
    python3 -I -m unittest discover -s apps/ios/scripts -p 'test_*.py'   # from conn/

No live Mac commands, no network, no signing, no installs.
"""

from __future__ import annotations

import contextlib
from datetime import datetime, timedelta, timezone
import fcntl
import hashlib
import io
import json
import os
from pathlib import Path
import plistlib
import shutil
import stat
import struct
import sys
import tempfile
import unittest
import zlib

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ios_release as R  # noqa: E402

# Deliberate canary secrets that must NEVER appear in any output, state, or error message.
CANARY_UDID = "00008130-0011223344556677"
CANARY_CORE_ID = "11112222-3333-4444-5555-666677778888"
CANARY_CERT_CN = "Apple Development: Canary Maintainer (CANARYMEM1)"
CANARY_PROFILE_UUID = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
CANARY_PROFILE_NAME = "Conn Secret Dev Profile Canary"
CANARY_OTHER_UDID = "00008130-9999888877776666"

COMMIT_A = "a" * 40
COMMIT_B = "b" * 40
CI_UNSIGNED_SHA_A = "c" * 64
CI_ARTIFACT_ID = 424242
FIXED_NOW = datetime(2026, 12, 15, 22, 0, 0, tzinfo=timezone.utc)


# ---- Pure-Python DER X.509 certificate builder (offline, no openssl) --------

def _der_len(n: int) -> bytes:
    if n < 0x80:
        return bytes([n])
    raw = n.to_bytes((n.bit_length() + 7) // 8, "big")
    return bytes([0x80 | len(raw)]) + raw


def _der_tlv(tag: int, body: bytes) -> bytes:
    return bytes([tag]) + _der_len(len(body)) + body


def _der_oid(oid: str) -> bytes:
    arcs = [int(p) for p in oid.split(".")]
    out = bytearray([arcs[0] * 40 + arcs[1]])
    for arc in arcs[2:]:
        chunks = [arc & 0x7F]
        arc >>= 7
        while arc:
            chunks.append((arc & 0x7F) | 0x80)
            arc >>= 7
        out.extend(reversed(chunks))
    return _der_tlv(0x06, bytes(out))


def _der_utc(dt: datetime) -> bytes:
    s = dt.astimezone(timezone.utc).strftime("%y%m%d%H%M%SZ").encode("ascii")
    return _der_tlv(0x17, s)


def build_der_cert(
    *,
    cn: str = CANARY_CERT_CN,
    ou: str = R.TEAM_ID,
    not_before: datetime = FIXED_NOW - timedelta(days=30),
    not_after: datetime = FIXED_NOW + timedelta(days=300),
    serial: int = 1,
) -> bytes:
    version = _der_tlv(0xA0, _der_tlv(0x02, b"\x02"))
    serial_tlv = _der_tlv(0x02, serial.to_bytes(max(1, (serial.bit_length() + 8) // 8), "big"))
    sig_alg = _der_tlv(0x30, _der_oid("1.2.840.113549.1.1.11") + _der_tlv(0x05, b""))
    issuer = _der_tlv(0x30, _der_tlv(0x31, _der_tlv(0x30, _der_oid("2.5.4.3") + _der_tlv(0x0C, b"Apple WWDR"))))
    validity = _der_tlv(0x30, _der_utc(not_before) + _der_utc(not_after))
    rdn_cn = _der_tlv(0x31, _der_tlv(0x30, _der_oid("2.5.4.3") + _der_tlv(0x0C, cn.encode("utf-8"))))
    rdn_ou = _der_tlv(0x31, _der_tlv(0x30, _der_oid("2.5.4.11") + _der_tlv(0x13, ou.encode("utf-8"))))
    subject = _der_tlv(0x30, rdn_cn + rdn_ou)
    spki = _der_tlv(0x30, _der_tlv(0x30, _der_oid("1.2.840.10045.2.1")) + _der_tlv(0x03, b"\x00\x04"))
    tbs = _der_tlv(0x30, version + serial_tlv + sig_alg + issuer + validity + subject + spki)
    return _der_tlv(0x30, tbs + sig_alg + _der_tlv(0x03, b"\x00\x01"))


# ---- Pure-Python thin arm64 iOS Mach-O builder ------------------------------

def build_ios_macho(
    *,
    platform: int = R.PLATFORM_IOS,
    cputype: int = R.CPU_TYPE_ARM64,
    sig_slot: int = 0x400,
    dataoff: int = 0x7C00,
) -> tuple[bytes, bytes]:
    """Return `(original_with_sig, stripped_without_sig)` modeled on arm64 16 KiB pages."""
    buf = bytearray(dataoff + sig_slot)

    def put_u32(at: int, *vals: int) -> None:
        for i, v in enumerate(vals):
            struct.pack_into("<I", buf, at + i * 4, v)

    # Header: 6 load commands totaling 520 bytes:
    # PAGEZERO(72) + TEXT(72+3*80=312) + LINKEDIT(72) + BUILD_VERSION(24) + SYMTAB(24) + CODE_SIGNATURE(16) = 520
    put_u32(0, R.MH_MAGIC_64, cputype, R.CPU_SUBTYPE_ARM64_ALL, R.MH_EXECUTE, 6, 520, 0x200085, 0)

    def segment(at: int, name: bytes, vmaddr: int, vmsize: int, fileoff: int, filesize: int, prot: int, nsects: int = 0) -> None:
        put_u32(at, R.LC_SEGMENT_64, 72 + 80 * nsects)
        buf[at + 8 : at + 8 + len(name)] = name
        struct.pack_into("<QQQQ", buf, at + 24, vmaddr, vmsize, fileoff, filesize)
        put_u32(at + 56, prot, prot, nsects, 0)

    segment(32, b"__PAGEZERO", 0, 0x100000000, 0, 0, 0)
    segment(104, b"__TEXT", 0x100000000, 0x4000, 0, 0x4000, 5, 3)
    for idx, sname in enumerate((b"__text", b"__const", b"__cstring")):
        at = 176 + idx * 80
        buf[at : at + len(sname)] = sname
        buf[at + 16 : at + 22] = b"__TEXT"
        put_u32(at + 32, 0x1000 + idx * 4, 1, 4, 0, 0x1000 + idx * 4, 2)
    put_u32(0x1000, 0xD65F03C0)  # arm64 `ret`

    linkedit_at = 416
    payload = dataoff - 8 - 0x4000
    linkedit_filesize = len(buf) - 0x4000
    linkedit_vmsize = ((linkedit_filesize + 0x3FFF) // 0x4000) * 0x4000
    segment(linkedit_at, b"__LINKEDIT", 0x100004000, linkedit_vmsize, 0x4000, linkedit_filesize, 1)

    # LC_BUILD_VERSION at 488 (size 24)
    put_u32(488, R.LC_BUILD_VERSION, 24, platform, 0x001B0000, 0x001B0000, 0)
    # LC_SYMTAB at 512 (size 24)
    put_u32(512, 2, 24, 0x4000, 0, 0x4000, payload)
    # LC_CODE_SIGNATURE at 536 (size 16, terminal)
    put_u32(536, R.LC_CODE_SIGNATURE, 16, dataoff, sig_slot)

    # Embedded SuperBlob header
    struct.pack_into(">III", buf, dataoff, R.CSMAGIC_EMBEDDED_SIGNATURE, 0x40, 1)

    stripped = bytearray(buf[: dataoff - 8])
    struct.pack_into("<I", stripped, 16, 5)        # ncmds = 5
    struct.pack_into("<I", stripped, 20, 504)      # sizeofcmds = 504
    struct.pack_into("<Q", stripped, linkedit_at + 48, payload)  # filesize = payload (vmsize retained!)
    stripped[536:552] = b"\x00" * 16
    return bytes(buf), bytes(stripped)


# ---- Pure-Python Unix-mode ZIP builder --------------------------------------

def build_unix_zip(members: list[dict[str, object]]) -> bytes:
    """Build a stored Unix-made ZIP with exact modes, types, and CRCs."""
    locals_buf: list[bytes] = []
    centrals_buf: list[bytes] = []
    offset = 0
    for m in members:
        mtype = str(m["type"])
        raw_path = str(m["path"])
        name_bytes = (raw_path + "/" if mtype == "dir" and not raw_path.endswith("/") else raw_path).encode("utf-8")
        if mtype == "dir":
            data = b""
        elif mtype == "symlink":
            data = str(m.get("link", "/etc/passwd")).encode("utf-8")
        else:
            raw_data = m.get("data", b"")
            data = raw_data.encode("utf-8") if isinstance(raw_data, str) else bytes(raw_data)  # type: ignore[arg-type]
        kind_bits = {"file": 0o100000, "dir": 0o040000, "symlink": 0o120000}[mtype]
        default_mode = 0o755 if mtype == "dir" else 0o644
        mode = int(m.get("mode", default_mode))  # type: ignore[arg-type]
        flags = int(m.get("flags", 0))  # type: ignore[arg-type]
        made_by = int(m.get("made_by", 0x031E))  # type: ignore[arg-type]
        crc = zlib.crc32(data) & 0xFFFFFFFF

        local = struct.pack(
            "<IHHHHHIIIHH",
            0x04034B50, 20, flags, 0, 0, 0, crc, len(data), len(data), len(name_bytes), 0,
        )
        central = struct.pack(
            "<IHHHHHHIIIHHHHHII",
            0x02014B50, made_by, 20, flags, 0, 0, 0, crc, len(data), len(data),
            len(name_bytes), 0, 0, 0, 0, ((kind_bits | mode) << 16), offset,
        )
        locals_buf.extend((local, name_bytes, data))
        centrals_buf.extend((central, name_bytes))
        offset += len(local) + len(name_bytes) + len(data)

    cd = b"".join(centrals_buf)
    eocd = struct.pack("<IHHHHIIH", 0x06054B50, 0, 0, len(members), len(members), len(cd), offset, 0)
    return b"".join(locals_buf) + cd + eocd


def make_info_plist(
    *,
    version: str = "0.1.0",
    build: str = "145",
    bundle_id: str = R.BUNDLE_ID,
    platforms: list[str] | None = None,
    dt_platform: str = "iphoneos",
    extra: dict[str, object] | None = None,
    fmt: plistlib.PlistFormat = plistlib.FMT_BINARY,
) -> bytes:
    payload: dict[str, object] = {
        "CFBundleDisplayName": "Commander",
        "CFBundleExecutable": "Conn",
        "CFBundleIdentifier": bundle_id,
        "CFBundleName": "Conn",
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version,
        "CFBundleVersion": build,
        "CFBundleSupportedPlatforms": platforms if platforms is not None else ["iPhoneOS"],
        "DTPlatformName": dt_platform,
        "UIDeviceFamily": [1],
        "MinimumOSVersion": "27.0",
    }
    if extra:
        payload.update(extra)
    return plistlib.dumps(payload, fmt=fmt)


def make_unsigned_bundle_members(
    *,
    version: str = "0.1.0",
    build: str = "145",
    exe_bytes: bytes | None = None,
    info_bytes: bytes | None = None,
    extra: list[dict[str, object]] | None = None,
) -> list[dict[str, object]]:
    if exe_bytes is None:
        exe_bytes, _ = build_ios_macho()
    if info_bytes is None:
        info_bytes = make_info_plist(version=version, build=build)
    members: list[dict[str, object]] = [
        {"path": "Conn.app", "type": "dir", "mode": 0o755},
        {"path": "Conn.app/Info.plist", "type": "file", "mode": 0o644, "data": info_bytes},
        {"path": "Conn.app/Conn", "type": "file", "mode": 0o755, "data": exe_bytes},
        {"path": "Conn.app/Assets.car", "type": "file", "mode": 0o644, "data": b"BOMStore-assets"},
        {"path": "Conn.app/DesignKit_DesignKit.bundle", "type": "dir", "mode": 0o755},
        {"path": "Conn.app/DesignKit_DesignKit.bundle/tokens.json", "type": "file", "mode": 0o644, "data": b'{"theme":"dark"}'},
    ]
    if extra:
        members.extend(extra)
    return members


def make_evidence(
    *,
    zip_bytes: bytes,
    members: list[dict[str, object]],
    version: str = "0.1.0",
    build: str = "145",
    commit: str = COMMIT_A,
    release_id: str | None = None,
    created_at: datetime = FIXED_NOW - timedelta(minutes=10),
    overrides: dict[str, object] | None = None,
) -> dict[str, object]:
    files = []
    for m in members:
        if m["type"] != "file":
            continue
        raw = m.get("data", b"")
        b = raw.encode("utf-8") if isinstance(raw, str) else bytes(raw)  # type: ignore[arg-type]
        files.append({
            "path": m["path"],
            "sha256": hashlib.sha256(b).hexdigest(),
            "size_bytes": len(b),
            "mode": f"{int(m.get('mode', 0o644)):04o}",  # type: ignore[arg-type]
        })
    ev: dict[str, object] = {
        "schema": R.SCHEMA_EVIDENCE,
        "release_id": release_id or f"rel-{version}-b{build}-{commit[:8]}",
        "created_at": created_at.isoformat().replace("+00:00", "Z"),
        "source": {
            "repository": R.REPOSITORY,
            "ref": R.ALLOWED_REF,
            "commit": commit,
            "scheme": R.ALLOWED_SCHEME,
            "configuration": R.ALLOWED_CONFIGURATION,
            "project_path": R.ALLOWED_PROJECT_PATH,
            "ci_artifact_id": CI_ARTIFACT_ID,
            "ci_unsigned_sha256": CI_UNSIGNED_SHA_A,
            "build_host": "ci-run-987654321-attempt-1",
        },
        "checks": {
            "ci_verified": True,
            "ci_workflow": R.ALLOWED_CI_WORKFLOW,
            "ci_run_id": 987654321,
            "ci_run_attempt": 1,
            "ci_head_sha": commit,
            "xcode_tests_passed": True,
            "required_checks_passed": True,
        },
        "artifact": {
            "filename": f"Conn-{version}-{build}-unsigned.zip",
            "bundle_name": R.BUNDLE_NAME,
            "bundle_id": R.BUNDLE_ID,
            "marketing_version": version,
            "build_number": build,
            "sha256": hashlib.sha256(zip_bytes).hexdigest(),
            "size_bytes": len(zip_bytes),
            "signed": False,
            "files": files,
        },
    }
    if overrides:
        for k, v in overrides.items():
            if isinstance(v, dict) and isinstance(ev.get(k), dict):
                ev[k].update(v)  # type: ignore[union-attr]
            else:
                ev[k] = v
    return ev


# ---- Offline Harness with Fake Apple Tools ----------------------------------

class OfflineHarness:
    """Isolated offline test environment with realistic fake Apple tool executables."""

    def __init__(self, root: Path) -> None:
        self.root = root
        os.chmod(root, 0o700)
        self.home = root / "home"
        self.home.mkdir(mode=0o700)
        self.config_dir = self.home / ".config" / "conn-ios-signing"
        self.config_dir.parent.mkdir(mode=0o700, parents=True)
        self.config_dir.mkdir(mode=0o700)
        self.state_dir = self.home / ".local" / "state" / "conn-ios-signing"
        self.keychain = self.home / "Library" / "Keychains" / "login.keychain-db"
        self.keychain.parent.mkdir(mode=0o700, parents=True)
        self.keychain.write_bytes(b"fake-login-keychain")
        os.chmod(self.keychain, 0o600)

        self.stage_in = root / "orchestrator-stage"
        self.stage_in.mkdir(mode=0o700)
        self.tmp_parent = root / "tmp"
        self.tmp_parent.mkdir(mode=0o700)
        self.bin_dir = root / "bin"
        self.bin_dir.mkdir(mode=0o700)
        self.fake_dir = root / "fake"
        self.fake_dir.mkdir(mode=0o700)
        self.log_path = root / "tool.log"
        self.log_path.write_text("", encoding="utf-8")

        # Default certificate, profile, xcent, Polar pin, and fake tool behavior
        self.cert_der = build_der_cert()
        self.cert_sha1 = hashlib.sha1(self.cert_der).hexdigest().upper()
        self.unsigned_macho, self.unsigned_stripped = build_ios_macho(sig_slot=0x400)
        self.signed_macho, self.signed_stripped = build_ios_macho(sig_slot=0x2400)  # crosses 16 KiB boundary!

        self.write_xcent()
        # Keep legacy Conn.xcent with get-task-allow=true beside Conn-Release.xcent to prove
        # automated release reads Conn-Release.xcent and preserves legacy Conn.xcent untouched.
        self.legacy_xcent_bytes = plistlib.dumps({
            "application-identifier": R.APP_IDENTIFIER,
            "com.apple.developer.team-identifier": R.TEAM_ID,
            "keychain-access-groups": [R.APP_IDENTIFIER],
            "get-task-allow": True,
        }, fmt=plistlib.FMT_XML)
        legacy = self.config_dir / "Conn.xcent"
        legacy.write_bytes(self.legacy_xcent_bytes)
        os.chmod(legacy, 0o600)
        self.write_profile()
        self.write_polar_pin()
        self.reset_fake_state()
        self._install_fake_tools()

    def write_xcent(self, entitlements: dict[str, object] | None = None, *, mode: int = 0o600) -> Path:
        data = entitlements if entitlements is not None else {
            "application-identifier": R.APP_IDENTIFIER,
            "com.apple.developer.team-identifier": R.TEAM_ID,
            "keychain-access-groups": [R.APP_IDENTIFIER],
        }
        p = self.config_dir / R.RELEASE_XCENT_FILENAME
        p.write_bytes(plistlib.dumps(data, fmt=plistlib.FMT_XML))
        os.chmod(p, mode)
        return p

    def write_profile(self, overrides: dict[str, object] | None = None, *, mode: int = 0o600) -> Path:
        payload: dict[str, object] = {
            "UUID": CANARY_PROFILE_UUID,
            "Name": CANARY_PROFILE_NAME,
            "AppIDName": "Conn iOS Dev Secret",
            "ApplicationIdentifierPrefix": [R.TEAM_ID],
            "TeamIdentifier": [R.TEAM_ID],
            "Platform": ["iOS"],
            "CreationDate": FIXED_NOW - timedelta(days=10),
            "ExpirationDate": FIXED_NOW + timedelta(days=180),
            "ProvisionedDevices": [CANARY_UDID, CANARY_OTHER_UDID],
            "DeveloperCertificates": [self.cert_der],
            "Entitlements": {
                "application-identifier": R.APP_IDENTIFIER,
                "com.apple.developer.team-identifier": R.TEAM_ID,
                "aps-environment": "development",  # tolerated in the profile, never in the app
                # Real Apple iOS profiles include literal com.apple.token alongside TEAM.*
                "keychain-access-groups": [f"{R.TEAM_ID}.*", "com.apple.token"],
                "get-task-allow": True,
            },
        }
        if overrides:
            for k, v in overrides.items():
                if v is None:
                    payload.pop(k, None)
                else:
                    payload[k] = v
        # Wrap XML plist in a synthetic CMS envelope header/trailer so naive scraping differs from security cms -D
        xml_bytes = plistlib.dumps(payload, fmt=plistlib.FMT_XML)
        cms_bytes = b"FAKE_CMS_ENVELOPE\n" + xml_bytes + b"\nEND_FAKE_CMS"
        p = self.config_dir / "conn.mobileprovision"
        p.write_bytes(cms_bytes)
        os.chmod(p, mode)
        return p

    def write_polar_pin(self, overrides: dict[str, object] | None = None, *, mode: int = 0o600) -> Path:
        pin: dict[str, object] = {
            "schema": 1,
            "deviceName": "Polar",
            "udid": CANARY_UDID,
            "coreDeviceIdentifier": CANARY_CORE_ID,
            "platform": "iOS",
            "deviceClass": "iPhone",
        }
        if overrides:
            for k, v in overrides.items():
                if v is None:
                    pin.pop(k, None)
                else:
                    pin[k] = v
        p = self.config_dir / "polar-device.json"
        p.write_text(json.dumps(pin, indent=2), encoding="utf-8")
        os.chmod(p, mode)
        return p

    def set_fake(self, name: str, content: str | bytes) -> None:
        p = self.fake_dir / name
        if isinstance(content, bytes):
            p.write_bytes(content)
        else:
            p.write_text(content, encoding="utf-8")

    def reset_fake_state(self) -> None:
        self.set_fake("vmm_present", "0\n")
        self.set_fake("local_hostname", "nick\n")
        self.set_fake("short_hostname", "nick\n")
        self.set_fake("cms_rc", "0")
        self.set_fake(
            "find_identity_out",
            f'  1) {self.cert_sha1} "{CANARY_CERT_CN}"\n     1 valid identities found\n',
        )
        self.set_fake("codesign_sign_rc", "0")
        self.set_fake("codesign_sign_stderr", "")
        self.set_fake("codesign_verify_rc", "0")
        self.set_fake(
            "codesign_dvv",
            "\n".join([
                "Executable=/tmp/Conn.app/Conn",
                f"Identifier={R.BUNDLE_ID}",
                "Format=app bundle with Mach-O thin (arm64)",
                f"Authority={CANARY_CERT_CN}",
                "Authority=Apple Worldwide Developer Relations Certification Authority",
                "Authority=Apple Root CA",
                f"TeamIdentifier={R.TEAM_ID}",
            ]) + "\n",
        )
        self.set_fake("codesign_entitlements_override", "")
        self.set_fake("signed_exe.bin", self.signed_macho)
        self.set_fake("unsigned_stripped.bin", self.unsigned_stripped)
        self.set_fake("signed_stripped.bin", self.signed_stripped)
        self.set_fake("signed_extra_file", "")
        self.set_fake("tamper_resource", "")

        # Real Mac devicectl --omit-deprecated-fields-in-json shape (idle paired Polar over localNetwork)
        self.set_devices([self.make_device()])
        self.set_polar_app(version="0.1.0", build="144")
        self.set_fake("install_rc", "0")
        self.set_fake("install_outcome", "success")
        self.set_fake("install_updates_app", "1")
        self.set_fake("devices_sleep", "0")
        self.set_fake("apps_before_sleep", "0")
        self.set_fake("apps_after_sleep", "0")

    @staticmethod
    def make_device(
        *,
        identifier: str = CANARY_CORE_ID,
        udid: str = CANARY_UDID,
        name: str = "Polar",
        boot_state: str = "booted",
        dev_mode: int = 1,
        product_family: str | None = "iPhone",
        fidelity: str | None = "physical",
        os_platform: str | None = "iOS",
        extra_hardware: dict[str, object] | None = None,
        pairing_state: str = "paired",
        transport_type: str = "localNetwork",
        conn_state: str = "disconnected",
    ) -> dict[str, object]:
        hw: dict[str, object] = {"udid": udid}
        if product_family is not None:
            hw["productFamily"] = product_family
        if fidelity is not None:
            hw["fidelity"] = fidelity
        if os_platform is not None:
            hw["osPlatform"] = os_platform
        if extra_hardware:
            hw.update(extra_hardware)
        return {
            "identifier": identifier,
            "properties": {
                "state": {
                    "name": name,
                    "bootState": boot_state,
                    "developerModeStatus": {"enabled": {"mode": dev_mode}},
                },
                "hardware": hw,
                "connection": {
                    "pairingState": pairing_state,
                    "transportType": transport_type,
                    "state": conn_state,
                },
            },
        }

    def set_devices(self, devices: list[dict[str, object]], *, outcome: str = "success", rc: int = 0) -> None:
        self.set_fake("devices.json", json.dumps({"info": {"outcome": outcome}, "result": {"devices": devices}}))
        self.set_fake("devices_rc", str(rc))

    def set_polar_app(
        self,
        *,
        version: str | None = "0.1.0",
        build: str | None = "144",
        device_identifier: str = CANARY_CORE_ID,
        built_by_developer: bool = True,
        apps_override: list[dict[str, object]] | None = None,
        outcome: str = "success",
        rc: int = 0,
    ) -> None:
        if apps_override is not None:
            apps = apps_override
        elif version is None or build is None:
            apps = []
        else:
            apps = [{
                "bundleIdentifier": R.BUNDLE_ID,
                "version": version,
                "bundleVersion": build,
                "builtByDeveloper": built_by_developer,
                "name": "Conn",
            }]
        self.set_fake("polar_apps.json", json.dumps({
            "info": {"outcome": outcome},
            "result": {
                "deviceIdentifier": device_identifier,
                "matchingBundleIdentifier": R.BUNDLE_ID,
                "apps": apps,
            },
        }))
        self.set_fake("polar_apps_rc", str(rc))

    def stage_release(
        self,
        *,
        version: str = "0.1.0",
        build: str = "145",
        commit: str = COMMIT_A,
        release_id: str | None = None,
        members: list[dict[str, object]] | None = None,
        evidence_overrides: dict[str, object] | None = None,
        artifact_mode: int = 0o600,
        evidence_mode: int = 0o600,
        stage_dir: Path | None = None,
        swap_zip_bytes: bytes | None = None,
    ) -> tuple[Path, Path, str]:
        m = members if members is not None else make_unsigned_bundle_members(
            version=version, build=build, exe_bytes=self.unsigned_macho
        )
        zip_bytes = build_unix_zip(m)
        ev = make_evidence(
            zip_bytes=zip_bytes,
            members=m,
            version=version,
            build=build,
            commit=commit,
            release_id=release_id,
            overrides=evidence_overrides,
        )
        d = stage_dir if stage_dir is not None else self.stage_in
        art_path = d / f"Conn-{version}-{build}-{os.urandom(3).hex()}-unsigned.zip"
        ev_path = d / f"evidence-{version}-{build}-{os.urandom(3).hex()}.json"
        art_path.write_bytes(swap_zip_bytes if swap_zip_bytes is not None else zip_bytes)
        ev_path.write_text(json.dumps(ev, indent=2), encoding="utf-8")
        os.chmod(art_path, artifact_mode)
        os.chmod(ev_path, evidence_mode)
        return art_path, ev_path, hashlib.sha256(zip_bytes).hexdigest()

    def runtime(
        self,
        *,
        platform: str = "darwin",
        now_utc: datetime = FIXED_NOW,
        quick_timeout_seconds: int = R.TOOL_TIMEOUT_QUICK,
    ) -> R.RuntimeConfig:
        return R.RuntimeConfig(
            platform=platform,
            uid=os.getuid(),
            home=self.home,
            config_dir=self.config_dir,
            state_dir=self.state_dir,
            login_keychain=self.keychain,
            temp_parent=self.tmp_parent,
            codesign_bin=self.bin_dir / "codesign",
            security_bin=self.bin_dir / "security",
            ditto_bin=self.bin_dir / "ditto",
            xcrun_bin=self.bin_dir / "xcrun",
            scutil_bin=self.bin_dir / "scutil",
            sysctl_bin=self.bin_dir / "sysctl",
            hostname_bin=self.bin_dir / "hostname",
            now_utc=now_utc,
            quick_timeout_seconds=quick_timeout_seconds,
            extra_subprocess_env={
                "FAKE_DIR": str(self.fake_dir),
                "FAKE_LOG": str(self.log_path),
                "FAKE_PYTHON": sys.executable,
            },
        )

    def read_log(self) -> str:
        return self.log_path.read_text(encoding="utf-8")

    def _write_exe(self, name: str, body: str) -> None:
        p = self.bin_dir / name
        p.write_text(f"#!{sys.executable}\n{body}\n", encoding="utf-8")
        os.chmod(p, 0o700)

    def _install_fake_tools(self) -> None:
        self._write_exe("sysctl", """
import os, pathlib, sys
f = pathlib.Path(os.environ["FAKE_DIR"])
with open(os.environ["FAKE_LOG"], "a") as lg:
    lg.write("sysctl " + " ".join(sys.argv[1:]) + "\\n")
if sys.argv[1:] == ["-n", "kern.hv_vmm_present"]:
    sys.stdout.write((f / "vmm_present").read_text())
    sys.exit(0)
sys.exit(1)
""")
        self._write_exe("scutil", """
import os, pathlib, sys
f = pathlib.Path(os.environ["FAKE_DIR"])
with open(os.environ["FAKE_LOG"], "a") as lg:
    lg.write("scutil " + " ".join(sys.argv[1:]) + "\\n")
if sys.argv[1:] == ["--get", "LocalHostName"]:
    sys.stdout.write((f / "local_hostname").read_text())
    sys.exit(0)
sys.exit(1)
""")
        self._write_exe("hostname", """
import os, pathlib, sys
f = pathlib.Path(os.environ["FAKE_DIR"])
with open(os.environ["FAKE_LOG"], "a") as lg:
    lg.write("hostname " + " ".join(sys.argv[1:]) + "\\n")
if sys.argv[1:] == ["-s"]:
    sys.stdout.write((f / "short_hostname").read_text())
    sys.exit(0)
sys.exit(1)
""")
        self._write_exe("security", """
import os, pathlib, sys
f = pathlib.Path(os.environ["FAKE_DIR"])
with open(os.environ["FAKE_LOG"], "a") as lg:
    lg.write("security " + " ".join(sys.argv[1:]) + "\\n")
    for bad_env in ("DYLD_INSERT_LIBRARIES", "CODESIGN_ALLOCATE", "CONN_IOS_PROFILE", "PYTHONSTARTUP"):
        if os.environ.get(bad_env):
            lg.write(f"LEAKED_ENV {bad_env}\\n")
args = sys.argv[1:]
if len(args) >= 4 and args[0] == "cms" and args[1] == "-D" and args[2] == "-i":
    rc = int((f / "cms_rc").read_text().strip())
    if rc != 0:
        sys.exit(rc)
    raw = pathlib.Path(args[3]).read_bytes()
    s = raw.find(b"<?xml")
    e = raw.find(b"</plist>")
    if s == -1 or e == -1:
        sys.exit(1)
    sys.stdout.buffer.write(raw[s:e + len(b"</plist>")])
    sys.exit(0)
if len(args) >= 4 and args[0] == "find-identity" and "-v" in args and "-p" in args and "codesigning" in args:
    sys.stdout.write((f / "find_identity_out").read_text())
    sys.exit(0)
sys.stderr.write("unexpected security args\\n")
sys.exit(98)
""")
        self._write_exe("ditto", """
import os, pathlib, shutil, stat, struct, sys, zlib
with open(os.environ["FAKE_LOG"], "a") as lg:
    lg.write("ditto " + " ".join(sys.argv[1:]) + "\\n")
args = sys.argv[1:]
def make_zip(src_dir, dst_zip):
    src = pathlib.Path(src_dir)
    base = src.parent
    locals_buf, centrals_buf = [], []
    offset = 0
    entries = []
    def walk(cur):
        st = os.lstat(cur)
        rel = cur.relative_to(base).as_posix()
        mode = st.st_mode & 0o7777
        if stat.S_ISDIR(st.st_mode):
            entries.append((rel + "/", 0o040000 | mode, b""))
            for child in sorted(os.listdir(cur)):
                walk(cur / child)
        else:
            entries.append((rel, 0o100000 | mode, cur.read_bytes()))
    walk(src)
    for name, unix_mode, data in entries:
        nb = name.encode("utf-8")
        crc = zlib.crc32(data) & 0xFFFFFFFF
        loc = struct.pack("<IHHHHHIIIHH", 0x04034B50, 20, 0, 0, 0, 0, crc, len(data), len(data), len(nb), 0)
        cen = struct.pack("<IHHHHHHIIIHHHHHII", 0x02014B50, 0x031E, 20, 0, 0, 0, 0, crc, len(data), len(data), len(nb), 0, 0, 0, 0, unix_mode << 16, offset)
        locals_buf.extend((loc, nb, data))
        centrals_buf.extend((cen, nb))
        offset += len(loc) + len(nb) + len(data)
    cd = b"".join(centrals_buf)
    eocd = struct.pack("<IHHHHIIH", 0x06054B50, 0, 0, len(entries), len(entries), len(cd), offset, 0)
    pathlib.Path(dst_zip).write_bytes(b"".join(locals_buf) + cd + eocd)

def extract_zip(src_zip, dst_dir):
    import zipfile
    dst = pathlib.Path(dst_dir)
    with zipfile.ZipFile(src_zip) as zf:
        for info in zf.infolist():
            out = dst / info.filename
            mode = (info.external_attr >> 16) & 0o7777
            if info.is_dir():
                out.mkdir(parents=True, exist_ok=True)
                os.chmod(out, mode or 0o755)
            else:
                out.parent.mkdir(parents=True, exist_ok=True)
                out.write_bytes(zf.read(info.filename))
                os.chmod(out, mode or 0o644)

if "-x" in args and "-k" in args:
    extract_zip(args[-2], args[-1])
    sys.exit(0)
if "-c" in args and "-k" in args:
    make_zip(args[-2], args[-1])
    sys.exit(0)
# Directory copy
shutil.copytree(args[-2], args[-1], symlinks=True)
sys.exit(0)
""")
        self._write_exe("codesign", """
import os, pathlib, plistlib, sys
f = pathlib.Path(os.environ["FAKE_DIR"])
with open(os.environ["FAKE_LOG"], "a") as lg:
    lg.write("codesign " + " ".join(sys.argv[1:]) + "\\n")
args = sys.argv[1:]
def bundle_info(bundle_path):
    p = bundle_path / "Info.plist"
    if p.is_file():
        return plistlib.loads(p.read_bytes())
    return {}
if "--force" in args and "--sign" in args:
    rc = int((f / "codesign_sign_rc").read_text().strip())
    if rc != 0:
        err_msg = (f / "codesign_sign_stderr").read_text()
        if err_msg:
            sys.stderr.write(err_msg)
        sys.exit(rc)
    app = pathlib.Path(args[-1])
    info = bundle_info(app)
    bid = info.get("CFBundleIdentifier", "com.nckrtl.conn.ios")
    exe_name = info.get("CFBundleExecutable", "Conn")
    ent_path = pathlib.Path(args[args.index("--entitlements") + 1])
    ent_bytes = ent_path.read_bytes()
    (f / "last_signed_xcent.plist").write_bytes(ent_bytes)
    (f / f"signed_xcent_{bid}.plist").write_bytes(ent_bytes)
    cs_dir = app / "_CodeSignature"
    cs_dir.mkdir(exist_ok=True)
    os.chmod(cs_dir, 0o755)
    cr = cs_dir / "CodeResources"
    cr.write_bytes(b"<plist version='1.0'><dict/></plist>")
    os.chmod(cr, 0o644)
    # Replace executable with signed Mach-O fixture (mode 0755)
    exe = app / exe_name
    exe.write_bytes((f / "signed_exe.bin").read_bytes())
    os.chmod(exe, 0o755)
    extra = (f / "signed_extra_file").read_text().strip()
    if extra and app.suffix == ".app":
        ep = app / extra
        ep.parent.mkdir(parents=True, exist_ok=True)
        ep.write_bytes(b"injected")
        os.chmod(ep, 0o644)
    tamper = (f / "tamper_resource").read_text().strip()
    if tamper and app.suffix == ".app":
        tp = app / tamper
        tp.write_bytes(b"tampered")
    sys.exit(0)

if "--verify" in args:
    sys.exit(int((f / "codesign_verify_rc").read_text().strip()))

if args[:1] == ["-dvv"]:
    target = pathlib.Path(args[1])
    info = bundle_info(target)
    bid = info.get("CFBundleIdentifier", "")
    per_bid = f / f"codesign_dvv_{bid}"
    if per_bid.is_file():
        sys.stderr.write(per_bid.read_text())
    else:
        sys.stderr.write((f / "codesign_dvv").read_text())
    sys.exit(0)

if args[:4] == ["-d", "--entitlements", "-", "--xml"]:
    target = pathlib.Path(args[4])
    info = bundle_info(target)
    bid = info.get("CFBundleIdentifier", "")
    per_bid_override = f / f"codesign_entitlements_override_{bid}"
    override = (f / "codesign_entitlements_override").read_bytes()
    if per_bid_override.is_file() and per_bid_override.read_bytes():
        sys.stdout.buffer.write(per_bid_override.read_bytes())
    elif override:
        sys.stdout.buffer.write(override)
    elif (f / f"signed_xcent_{bid}.plist").is_file():
        sys.stdout.buffer.write((f / f"signed_xcent_{bid}.plist").read_bytes())
    else:
        sys.stdout.buffer.write((f / "last_signed_xcent.plist").read_bytes())
    sys.exit(0)

if args[:1] == ["--remove-signature"]:
    target = pathlib.Path(args[1])
    if "unsigned" in target.name:
        target.write_bytes((f / "unsigned_stripped.bin").read_bytes())
    else:
        target.write_bytes((f / "signed_stripped.bin").read_bytes())
    sys.exit(0)

sys.stderr.write("unexpected codesign args\\n")
sys.exit(98)
""")
        self._write_exe("xcrun", """
import json, os, pathlib, plistlib, sys, time
f = pathlib.Path(os.environ["FAKE_DIR"])
with open(os.environ["FAKE_LOG"], "a") as lg:
    lg.write("xcrun " + " ".join(sys.argv[1:]) + "\\n")
args = sys.argv[1:]
# Forbid any uninstall, launch, upload, pair, or settings subcommands
joined = " ".join(args)
for forbidden in ("uninstall", "launch", "altool", "notarytool", "pair", "settings", "process"):
    if forbidden in joined:
        sys.stderr.write(f"FORBIDDEN_XCRUN_CALL: {forbidden}\\n")
        sys.exit(99)

if args[:3] == ["devicectl", "list", "devices"]:
    assert "--omit-deprecated-fields-in-json" in args
    slp = float((f / "devices_sleep").read_text().strip())
    if slp > 0:
        time.sleep(slp)
    out = pathlib.Path(args[args.index("--json-output") + 1])
    out.write_text((f / "devices.json").read_text(), encoding="utf-8")
    sys.exit(int((f / "devices_rc").read_text().strip()))

if args[:4] == ["devicectl", "device", "info", "apps"]:
    assert "--omit-deprecated-fields-in-json" in args
    out = pathlib.Path(args[args.index("--json-output") + 1])
    slp_key = "apps_after_sleep" if out.name.startswith("apps-after-") else "apps_before_sleep"
    slp = float((f / slp_key).read_text().strip())
    if slp > 0:
        time.sleep(slp)
    out.write_text((f / "polar_apps.json").read_text(), encoding="utf-8")
    sys.exit(int((f / "polar_apps_rc").read_text().strip()))

if args[:4] == ["devicectl", "device", "install", "app"]:
    assert "--omit-deprecated-fields-in-json" in args
    out = pathlib.Path(args[args.index("--json-output") + 1])
    rc = int((f / "install_rc").read_text().strip())
    outcome = (f / "install_outcome").read_text().strip()
    dev_id = args[args.index("--device") + 1]
    app_path = pathlib.Path(args[-1])
    info = plistlib.loads((app_path / "Info.plist").read_bytes())
    if rc == 0 and outcome == "success" and (f / "install_updates_app").read_text().strip() == "1":
        apps_payload = {
            "info": {"outcome": "success"},
            "result": {
                "deviceIdentifier": dev_id,
                "matchingBundleIdentifier": info["CFBundleIdentifier"],
                "apps": [{
                    "bundleIdentifier": info["CFBundleIdentifier"],
                    "version": info["CFBundleShortVersionString"],
                    "bundleVersion": info["CFBundleVersion"],
                    "builtByDeveloper": True,
                    "name": info["CFBundleDisplayName"],
                }],
            },
        }
        (f / "polar_apps.json").write_text(json.dumps(apps_payload), encoding="utf-8")
    out.write_text(json.dumps({"info": {"outcome": outcome}, "result": {"installedApplications": []}}), encoding="utf-8")
    sys.exit(rc)

sys.stderr.write("unexpected xcrun args\\n")
sys.exit(98)
""")


# The scripts refuse group- or world-writable fixture folders, so the fixtures must be private whatever umask the
# caller runs with (a task check's launcher may run with 0002).
_saved_umask = None


def setUpModule() -> None:
    global _saved_umask
    _saved_umask = os.umask(0o022)


def tearDownModule() -> None:
    if _saved_umask is not None:
        os.umask(_saved_umask)


class TestIosPolarRelease(unittest.TestCase):
    def make_harness(self) -> OfflineHarness:
        td = tempfile.TemporaryDirectory(prefix="conn-ios-rel-test-")
        self.addCleanup(td.cleanup)
        return OfflineHarness(Path(td.name))

    def assert_no_canary_leaks(self, text: str, h: OfflineHarness) -> None:
        for secret in (
            CANARY_UDID,
            CANARY_CORE_ID,
            CANARY_CERT_CN,
            "CANARYMEM1",
            CANARY_PROFILE_UUID,
            CANARY_PROFILE_NAME,
            CANARY_OTHER_UDID,
            h.cert_sha1,
            h.cert_sha1.lower(),
        ):
            self.assertNotIn(secret, text, f"sensitive value leaked: {secret}")

    # ---- Happy path, retention, redaction, and status ----

    def test_happy_path_signs_verifies_retains_installs_and_rereads_without_leaks(self) -> None:
        h = self.make_harness()
        art, ev, sha = h.stage_release(version="0.1.0", build="145")
        code, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())

        self.assertEqual(code, R.EXIT_OK, res)
        self.assertEqual(res["status"], "installed")
        self.assertTrue(res["installed"])
        self.assertFalse(res["skipped"])
        self.assertFalse(res["app_launched"])
        self.assertEqual(res["bundle_id"], R.BUNDLE_ID)
        self.assertEqual(res["version"], "0.1.0")
        self.assertEqual(res["build_number"], "145")
        self.assertEqual(res["previous_build_number"], "144")
        self.assertEqual(res["unsigned_archive_sha256"], sha)
        # Legacy Conn.xcent preserved untouched
        self.assertEqual((h.config_dir / "Conn.xcent").read_bytes(), h.legacy_xcent_bytes)

        # Retained signed archive + .sha256 exist privately with mode 0600
        retained = Path(res["signed_archive_path"])
        self.assertTrue(retained.is_file())
        self.assertEqual(stat.S_IMODE(os.lstat(retained).st_mode), 0o600)
        self.assertEqual(hashlib.sha256(retained.read_bytes()).hexdigest(), res["signed_archive_sha256"])
        sha_file = Path(f"{retained}.sha256")
        self.assertTrue(sha_file.is_file())
        self.assertEqual(stat.S_IMODE(os.lstat(sha_file).st_mode), 0o600)
        self.assertIn(res["signed_archive_sha256"], sha_file.read_text())

        # Isolated staging directory was cleaned up
        self.assertEqual(list(h.tmp_parent.iterdir()), [])

        # Tool call sequence: codesign uses --generate-entitlement-der --timestamp=none,
        # NO --options runtime, NO uninstall/launch/upload, and info apps ran BEFORE and AFTER install.
        log = h.read_log()
        self.assertIn("--generate-entitlement-der", log)
        self.assertIn("--timestamp=none", log)
        self.assertNotIn("--options runtime", log)
        self.assertIn("--test-requirement", log)
        self.assertNotIn("FORBIDDEN_XCRUN_CALL", log)
        lines = log.splitlines()
        info_idxs = [i for i, l in enumerate(lines) if "devicectl device info apps" in l]
        install_idxs = [i for i, l in enumerate(lines) if "devicectl device install app" in l]
        self.assertEqual(len(info_idxs), 2)
        self.assertEqual(len(install_idxs), 1)
        self.assertLess(info_idxs[0], install_idxs[0])
        self.assertLess(install_idxs[0], info_idxs[1])

        # Zero canary leaks in output, state.json, or sha256 file
        state_text = (h.state_dir / "state.json").read_text(encoding="utf-8")
        self.assert_no_canary_leaks(json.dumps(res), h)
        self.assert_no_canary_leaks(state_text, h)
        self.assert_no_canary_leaks(sha_file.read_text(encoding="utf-8"), h)

        # Read-only status reports updated Polar build, ledger high-water, and leaks nothing
        sc, status = R.execute_status(ctx=h.runtime())
        self.assertEqual(sc, R.EXIT_OK, status)
        self.assertEqual(status["polar_installed_version"], "0.1.0")
        self.assertEqual(status["polar_installed_build"], "145")
        self.assertEqual(status["ledger_high_water_build"], "145")
        self.assertIsNone(status["pending_install"])
        self.assertNotIn("signed_archive_path", json.dumps(status))
        self.assert_no_canary_leaks(json.dumps(status), h)

    def test_accepts_xcent_with_explicit_false_and_private_parent_dir_staging_and_connecting_tunnel(self) -> None:
        h = self.make_harness()
        h.write_xcent({
            "application-identifier": R.APP_IDENTIFIER,
            "com.apple.developer.team-identifier": R.TEAM_ID,
            "keychain-access-groups": [R.APP_IDENTIFIER],
            "get-task-allow": False,
        })
        # Paired Polar reporting connection.state="connecting" wakes cleanly via pinned info apps
        h.set_devices([h.make_device(conn_state="connecting")])
        # Artifact is 0644 inside a 0700 private staging directory -> accepted
        art, ev, sha = h.stage_release(version="0.1.0", build="145", artifact_mode=0o644, evidence_mode=0o644)
        code, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(code, R.EXIT_OK, res)
        self.assertEqual(res["status"], "installed")

    def test_accepts_profile_without_aps_environment(self) -> None:
        # Conn registers for no push, so a profile that grants no aps-environment is enough.
        h = self.make_harness()
        h.write_profile({"Entitlements": {
            "application-identifier": R.APP_IDENTIFIER,
            "com.apple.developer.team-identifier": R.TEAM_ID,
            "keychain-access-groups": [f"{R.TEAM_ID}.*", "com.apple.token"],
            "get-task-allow": True,
        }})
        art, ev, sha = h.stage_release(version="0.1.0", build="145")
        code, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(code, R.EXIT_OK, res)
        self.assertEqual(res["status"], "installed")

    # ---- Host & filesystem safety refusals ----

    def test_refuses_non_nick_host_and_vm(self) -> None:
        h = self.make_harness()
        art, ev, sha = h.stage_release()
        code, res = R.execute_release(
            artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime(platform="linux")
        )
        self.assertEqual(code, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "host_refused")

        h.set_fake("vmm_present", "1\n")
        code, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "host_refused")

        h.set_fake("vmm_present", "0\n")
        h.set_fake("local_hostname", "mini\n")
        code, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "host_refused")
        self.assertNotIn("codesign ", h.read_log())
        self.assertNotIn("devicectl", h.read_log())

    def test_refuses_symlink_redirection_and_non_private_permissions(self) -> None:
        h = self.make_harness()
        art, ev, sha = h.stage_release()

        # Symlinked artifact
        sym_art = h.stage_in / "link.zip"
        sym_art.symlink_to(art)
        code, res = R.execute_release(artifact_path=sym_art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(code, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "symlink_rejected")

        # Symlinked profile
        real_prof = h.root / "real.mobileprovision"
        shutil.copyfile(h.config_dir / "conn.mobileprovision", real_prof)
        os.chmod(real_prof, 0o600)
        (h.config_dir / "conn.mobileprovision").unlink()
        (h.config_dir / "conn.mobileprovision").symlink_to(real_prof)
        code, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "symlink_rejected")

        # Non-private config dir permissions (0755)
        (h.config_dir / "conn.mobileprovision").unlink()
        shutil.copyfile(real_prof, h.config_dir / "conn.mobileprovision")
        os.chmod(h.config_dir / "conn.mobileprovision", 0o600)
        os.chmod(h.config_dir, 0o755)
        code, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "unsafe_permissions")

        # Non-private artifact inside non-private staging directory
        os.chmod(h.config_dir, 0o700)
        pub_stage = h.root / "public-stage"
        pub_stage.mkdir(mode=0o755)
        os.chmod(pub_stage, 0o755)
        art2, ev2, sha2 = h.stage_release(stage_dir=pub_stage, artifact_mode=0o644, evidence_mode=0o600)
        code, res = R.execute_release(artifact_path=art2, evidence_path=ev2, expected_sha256=sha2, ctx=h.runtime())
        self.assertEqual(res["error_code"], "unsafe_permissions")

    # ---- Profile, entitlements, and keychain identity refusals ----

    def test_refuses_bad_profile_entitlements_and_identities(self) -> None:
        h = self.make_harness()
        art, ev, sha = h.stage_release()

        # Expired profile
        h.write_profile({"ExpirationDate": FIXED_NOW - timedelta(minutes=1)})
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "profile_expired")
        self.assert_no_canary_leaks(json.dumps(res), h)

        # Profile missing Polar UDID
        h.write_profile({"ProvisionedDevices": [CANARY_OTHER_UDID]})
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "profile_ineligible")
        self.assert_no_canary_leaks(json.dumps(res), h)

        # Enterprise / TestFlight / wildcard app-id profiles
        h.write_profile({"ProvisionsAllDevices": True})
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "profile_refused")

        h.write_profile({"Entitlements": {
            "application-identifier": R.APP_IDENTIFIER,
            "com.apple.developer.team-identifier": R.TEAM_ID,
            "keychain-access-groups": [R.APP_IDENTIFIER],
            "com.apple.developer.icloud-services": ["CloudKit"],
        }})
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "profile_entitlements_refused")

        # The app requests no push: Conn-Release.xcent with aps-environment is refused.
        h.write_profile()
        h.write_xcent({
            "application-identifier": R.APP_IDENTIFIER,
            "com.apple.developer.team-identifier": R.TEAM_ID,
            "aps-environment": "development",
            "keychain-access-groups": [R.APP_IDENTIFIER],
        })
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "entitlements_refused")
        h.write_xcent()

        # Profile with ONLY com.apple.token (missing actual TEAM.* / APP_ID grant) -> refused
        h.write_profile({"Entitlements": {
            "application-identifier": R.APP_IDENTIFIER,
            "com.apple.developer.team-identifier": R.TEAM_ID,
            "keychain-access-groups": ["com.apple.token"],
        }})
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "profile_entitlements_refused")

        # Profile with unauthorized third-party keychain group alongside com.apple.token -> refused
        h.write_profile({"Entitlements": {
            "application-identifier": R.APP_IDENTIFIER,
            "com.apple.developer.team-identifier": R.TEAM_ID,
            "keychain-access-groups": [f"{R.TEAM_ID}.*", "com.apple.token", "OTHERTEAM.*"],
        }})
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "profile_entitlements_refused")

        # CMS verification failure
        h.write_profile()
        h.set_fake("cms_rc", "1")
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "profile_invalid")
        h.set_fake("cms_rc", "0")

        # Signed app Conn-Release.xcent must NEVER allow com.apple.token (profile-only!)
        h.write_xcent({
            "application-identifier": R.APP_IDENTIFIER,
            "com.apple.developer.team-identifier": R.TEAM_ID,
            "keychain-access-groups": [R.APP_IDENTIFIER, "com.apple.token"],
        })
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "entitlements_refused")

        # Disallowed Conn-Release.xcent entitlements (get-task-allow=true or extra group)
        h.write_xcent({
            "application-identifier": R.APP_IDENTIFIER,
            "com.apple.developer.team-identifier": R.TEAM_ID,
            "keychain-access-groups": [R.APP_IDENTIFIER],
            "get-task-allow": True,
        })
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "entitlements_refused")

        h.write_xcent({
            "application-identifier": R.APP_IDENTIFIER,
            "com.apple.developer.team-identifier": R.TEAM_ID,
            "keychain-access-groups": [R.APP_IDENTIFIER],
            "com.apple.security.application-groups": ["group.evil"],
        })
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "entitlements_refused")

        # Missing or ambiguous keychain identity
        h.write_xcent()
        h.set_fake("find_identity_out", "     0 valid identities found\n")
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "identity_unavailable")

        cert2 = build_der_cert(cn="Apple Development: Second Cert (CANARYMEM2)", serial=2)
        sha2 = hashlib.sha1(cert2).hexdigest().upper()
        h.write_profile({"DeveloperCertificates": [h.cert_der, cert2]})
        h.set_fake(
            "find_identity_out",
            f'  1) {h.cert_sha1} "{CANARY_CERT_CN}"\n'
            f'  2) {sha2} "Apple Development: Second Cert (CANARYMEM2)"\n',
        )
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "identity_unavailable")
        self.assert_no_canary_leaks(json.dumps(res), h)
        self.assertNotIn("CANARYMEM2", json.dumps(res))

    # ---- Evidence, digest, archive structure, nested code & Mach-O refusals ----

    def test_refuses_bad_evidence_and_digest_mismatches(self) -> None:
        h = self.make_harness()
        art, ev, sha = h.stage_release()

        # Wrong CLI pinned sha256
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256="0" * 64, ctx=h.runtime())
        self.assertEqual(res["error_code"], "digest_mismatch")

        # Wrong evidence sha256 pin
        _, res = R.execute_release(
            artifact_path=art, evidence_path=ev, expected_sha256=sha, expected_evidence_sha256="f" * 64, ctx=h.runtime()
        )
        self.assertEqual(res["error_code"], "evidence_digest_mismatch")

        # Tampered zip bytes on disk
        art_t, ev_t, sha_t = h.stage_release(swap_zip_bytes=b"tampered-bytes")
        _, res = R.execute_release(artifact_path=art_t, evidence_path=ev_t, expected_sha256=sha_t, ctx=h.runtime())
        self.assertEqual(res["error_code"], "digest_mismatch")

        # Non-main ref, Debug config, invalid CI provenance, v1 evidence schema, failed CI/tests, stale evidence
        bad_cases = [
            ({"schema": "conn-ios-unsigned-release-evidence/1"}, "evidence_invalid"),
            ({"source": {"ref": "refs/heads/feature"}}, "source_refused"),
            ({"source": {"repository": "someone/fork"}}, "source_refused"),
            ({"source": {"configuration": "Debug"}}, "source_refused"),
            ({"source": {"ci_artifact_id": 0}}, "source_refused"),
            ({"source": {"ci_artifact_id": "424242"}}, "source_refused"),
            ({"source": {"ci_unsigned_sha256": "not-a-sha"}}, "source_refused"),
            ({"source": {"build_host": "nick"}}, "source_refused"),
            ({"checks": {"ci_verified": False}}, "checks_refused"),
            ({"checks": {"xcode_tests_passed": False}}, "checks_refused"),
            ({"checks": {"ci_head_sha": COMMIT_B}}, "checks_refused"),
            ({"checks": {"ci_run_attempt": 0}}, "checks_refused"),
            ({"created_at": (FIXED_NOW - timedelta(hours=97)).isoformat().replace("+00:00", "Z")}, "evidence_stale"),
        ]
        for overrides, expected_code in bad_cases:
            a, e, s = h.stage_release(evidence_overrides=overrides)
            _, res = R.execute_release(artifact_path=a, evidence_path=e, expected_sha256=s, ctx=h.runtime())
            self.assertEqual(res["error_code"], expected_code, overrides)

        # 72h-old (3-day) evidence passes when exact bytes & digests match (covers ~72h offline Polar retries)
        a72, e72, s72 = h.stage_release(
            evidence_overrides={"created_at": (FIXED_NOW - timedelta(hours=72)).isoformat().replace("+00:00", "Z")}
        )
        code, res = R.execute_release(artifact_path=a72, evidence_path=e72, expected_sha256=s72, ctx=h.runtime())
        self.assertEqual(code, R.EXIT_OK, res)
        self.assertEqual(res["status"], "installed")

    def test_refuses_unsafe_archives_nested_code_extensions_and_simulator_builds(self) -> None:
        h = self.make_harness()

        # Symlink in zip
        a, e, s = h.stage_release(members=make_unsigned_bundle_members(
            exe_bytes=h.unsigned_macho,
            extra=[{"path": "Conn.app/link", "type": "symlink", "link": "/etc/passwd"}],
        ))
        _, res = R.execute_release(artifact_path=a, evidence_path=e, expected_sha256=s, ctx=h.runtime())
        self.assertEqual(res["error_code"], "archive_unsafe")

        # Path traversal
        a, e, s = h.stage_release(members=make_unsigned_bundle_members(
            exe_bytes=h.unsigned_macho,
            extra=[{"path": "Conn.app/../../escape", "type": "file", "data": b"x"}],
        ))
        _, res = R.execute_release(artifact_path=a, evidence_path=e, expected_sha256=s, ctx=h.runtime())
        self.assertEqual(res["error_code"], "archive_unsafe")

        # Case-insensitive collision
        a, e, s = h.stage_release(members=make_unsigned_bundle_members(
            exe_bytes=h.unsigned_macho,
            extra=[{"path": "Conn.app/info.plist", "type": "file", "data": b"collide"}],
        ))
        _, res = R.execute_release(artifact_path=a, evidence_path=e, expected_sha256=s, ctx=h.runtime())
        self.assertEqual(res["error_code"], "archive_unsafe")

        # App extension under PlugIns
        a, e, s = h.stage_release(members=make_unsigned_bundle_members(
            exe_bytes=h.unsigned_macho,
            extra=[
                {"path": "Conn.app/PlugIns", "type": "dir"},
                {"path": "Conn.app/PlugIns/Widget.appex", "type": "dir"},
                {"path": "Conn.app/PlugIns/Widget.appex/Info.plist", "type": "file", "data": b"<plist/>"},
            ],
        ))
        _, res = R.execute_release(artifact_path=a, evidence_path=e, expected_sha256=s, ctx=h.runtime())
        self.assertEqual(res["error_code"], "nested_code_refused")

        # Embedded framework
        a, e, s = h.stage_release(members=make_unsigned_bundle_members(
            exe_bytes=h.unsigned_macho,
            extra=[
                {"path": "Conn.app/Frameworks", "type": "dir"},
                {"path": "Conn.app/Frameworks/Extra.framework", "type": "dir"},
            ],
        ))
        _, res = R.execute_release(artifact_path=a, evidence_path=e, expected_sha256=s, ctx=h.runtime())
        self.assertEqual(res["error_code"], "nested_code_refused")

        # Nested Mach-O disguised as non-executable resource inside SwiftPM bundle
        a, e, s = h.stage_release(members=make_unsigned_bundle_members(
            exe_bytes=h.unsigned_macho,
            extra=[{"path": "Conn.app/DesignKit_DesignKit.bundle/hidden", "type": "file", "mode": 0o644, "data": h.unsigned_macho}],
        ))
        _, res = R.execute_release(artifact_path=a, evidence_path=e, expected_sha256=s, ctx=h.runtime())
        self.assertEqual(res["error_code"], "nested_code_refused")

        # Nested shell script
        a, e, s = h.stage_release(members=make_unsigned_bundle_members(
            exe_bytes=h.unsigned_macho,
            extra=[{"path": "Conn.app/helper", "type": "file", "mode": 0o644, "data": b"#!/bin/sh\necho pwn\n"}],
        ))
        _, res = R.execute_release(artifact_path=a, evidence_path=e, expected_sha256=s, ctx=h.runtime())
        self.assertEqual(res["error_code"], "nested_code_refused")

        # Pre-smuggled embedded.mobileprovision in unsigned input
        a, e, s = h.stage_release(members=make_unsigned_bundle_members(
            exe_bytes=h.unsigned_macho,
            extra=[{"path": "Conn.app/embedded.mobileprovision", "type": "file", "data": b"smuggled"}],
        ))
        _, res = R.execute_release(artifact_path=a, evidence_path=e, expected_sha256=s, ctx=h.runtime())
        self.assertEqual(res["error_code"], "archive_unsafe")

        # Simulator Info.plist
        a, e, s = h.stage_release(members=make_unsigned_bundle_members(
            exe_bytes=h.unsigned_macho,
            info_bytes=make_info_plist(platforms=["iPhoneSimulator"], dt_platform="iphonesimulator"),
        ))
        _, res = R.execute_release(artifact_path=a, evidence_path=e, expected_sha256=s, ctx=h.runtime())
        self.assertEqual(res["error_code"], "info_plist_wrong_platform")

        # Simulator Mach-O binary
        sim_macho, _ = build_ios_macho(platform=R.PLATFORM_IOSSIMULATOR)
        a, e, s = h.stage_release(members=make_unsigned_bundle_members(exe_bytes=sim_macho))
        _, res = R.execute_release(artifact_path=a, evidence_path=e, expected_sha256=s, ctx=h.runtime())
        self.assertEqual(res["error_code"], "macho_wrong_platform")
        self.assertNotRegex(h.read_log(), r"(?m)^codesign ")

    def test_info_plist_display_name_is_commander(self) -> None:
        info = R.validate_info_plist(make_info_plist(), "0.1.0", "145")
        self.assertEqual(info["CFBundleDisplayName"], "Commander")
        self.assertEqual(info["CFBundleExecutable"], "Conn")
        other = make_info_plist(extra={"CFBundleDisplayName": "Conn"})
        missing = plistlib.loads(make_info_plist())
        del missing["CFBundleDisplayName"]
        for plist in (other, plistlib.dumps(missing)):
            with self.assertRaises(R.ReleaseError) as caught:
                R.validate_info_plist(plist, "0.1.0", "145")
            self.assertEqual(caught.exception.code, "info_plist_mismatch")
            self.assertEqual(caught.exception.message, "Info.plist CFBundleDisplayName must be Commander")

    # ---- Post-signing verification refusals ----

    def test_refuses_post_sign_tampering_wrong_authority_and_entitlement_drift(self) -> None:
        h = self.make_harness()
        art, ev, sha = h.stage_release()

        # Ad-hoc signature refused
        h.set_fake("codesign_dvv", "Identifier=com.nckrtl.conn.ios\nSignature=adhoc\nTeamIdentifier=not set\n")
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "signature_refused")
        self.assertNotIn("devicectl device install", h.read_log())

        # Post-sign entitlement drift (get-task-allow flipped to true)
        h.reset_fake_state()
        h.set_fake("codesign_entitlements_override", plistlib.dumps({
            "application-identifier": R.APP_IDENTIFIER,
            "com.apple.developer.team-identifier": R.TEAM_ID,
            "keychain-access-groups": [R.APP_IDENTIFIER],
            "get-task-allow": True,
        }, fmt=plistlib.FMT_XML))
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "entitlements_refused")
        self.assertNotIn("devicectl device install", h.read_log())

        # Re-signed instruction byte change in Conn.app/Conn refused
        h.reset_fake_state()
        bad_orig = bytearray(h.signed_macho)
        bad_strip = bytearray(h.signed_stripped)
        bad_orig[0x1000] ^= 0x01
        bad_strip[0x1000] ^= 0x01
        h.set_fake("signed_exe.bin", bytes(bad_orig))
        h.set_fake("signed_stripped.bin", bytes(bad_strip))
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "signed_diff_refused")
        self.assertNotIn("devicectl device install", h.read_log())

        # Unexpected file added during signing refused
        h.reset_fake_state()
        h.set_fake("signed_extra_file", "extra.dat")
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "signed_diff_refused")

    # ---- Polar device checks, downgrade, skip-equal, failure & lost-reply retry ----

    def test_polar_absent_ambiguous_unpaired_and_app_absent_fail_closed(self) -> None:
        h = self.make_harness()
        art, ev, sha = h.stage_release()

        # Absent (another iPhone connected, NOT Polar -> never guess!)
        h.set_devices([h.make_device(
            identifier="99999999-9999-9999-9999-999999999999",
            udid=CANARY_OTHER_UDID,
            name="OtherPhone",
            conn_state="connected",
        )])
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "polar_not_found")

        # Ambiguous (two devices named Polar)
        h.set_devices([
            h.make_device(),
            h.make_device(identifier="99999999-9999-9999-9999-999999999999", udid=CANARY_OTHER_UDID, name="Polar"),
        ])
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "polar_ambiguous")

        # Unpaired Polar
        h.set_devices([h.make_device(pairing_state="unpaired")])
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "polar_unpaired")

        # Developer Mode disabled on Polar -> refused
        h.set_devices([h.make_device(dev_mode=0)])
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "polar_unavailable")

        # Wrong device family, non-physical fidelity, wrong osPlatform, missing required fields,
        # and mixed conflicting legacy/new hardware fields -> all refused (`polar_mismatch`)
        bad_hardware_cases = [
            h.make_device(product_family="iPad"),
            h.make_device(product_family="Apple Watch"),
            h.make_device(fidelity="virtual"),
            h.make_device(os_platform="watchOS"),
            h.make_device(os_platform="macOS"),
            # Legacy-only shape missing exact non-deprecated fields
            h.make_device(
                product_family=None,
                fidelity=None,
                os_platform=None,
                extra_hardware={"deviceType": "iPhone", "reality": "physical", "platform": "iOS"},
            ),
            # Mixed conflicting legacy + new values
            h.make_device(extra_hardware={"deviceType": "iPad"}),
            h.make_device(extra_hardware={"reality": "virtual"}),
            h.make_device(extra_hardware={"platform": "macOS"}),
        ]
        for bad_dev in bad_hardware_cases:
            h.set_devices([bad_dev])
            _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
            self.assertEqual(res["error_code"], "polar_mismatch", bad_dev)
            self.assertNotIn("devicectl device install", h.read_log())

        # Idle disconnected Polar whose on-demand tunnel fails during info apps -> never installs!
        h.set_devices([h.make_device(conn_state="disconnected")])
        h.set_polar_app(rc=1)
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "devicectl_info_failed")
        self.assertNotIn("devicectl device install", h.read_log())

        # Apps response deviceIdentifier mismatch -> refused, never installs!
        h.reset_fake_state()
        h.set_polar_app(device_identifier="99999999-9999-9999-9999-999999999999")
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "polar_mismatch")

        # Apps response builtByDeveloper=false -> refused, never installs!
        h.reset_fake_state()
        h.set_polar_app(built_by_developer=False)
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "installed_app_invalid")

        # App absent on Polar -> fail closed (in-place update only)
        h.reset_fake_state()
        h.set_polar_app(version=None, build=None)
        _, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(res["error_code"], "polar_app_not_installed")
        self.assertNotRegex(h.read_log(), r"(?m)^codesign ")

    def test_refuses_downgrade_and_skips_equal_build_without_signing_or_installing(self) -> None:
        h = self.make_harness()

        # Older build 143 vs installed 144 -> refused_downgrade (exit 3)
        art_old, ev_old, sha_old = h.stage_release(version="0.1.0", build="143")
        code, res = R.execute_release(artifact_path=art_old, evidence_path=ev_old, expected_sha256=sha_old, ctx=h.runtime())
        self.assertEqual(code, R.EXIT_DOWNGRADE)
        self.assertEqual(res["status"], "refused_downgrade")
        self.assertFalse(res["installed"])
        self.assertNotRegex(h.read_log(), r"(?m)^codesign ")
        self.assertNotIn("devicectl device install", h.read_log())

        # Older marketing version 0.0.9 even with higher build 145 -> refused_downgrade (exit 3)
        art_ver_down, ev_ver_down, sha_ver_down = h.stage_release(version="0.0.9", build="145")
        code, res = R.execute_release(
            artifact_path=art_ver_down, evidence_path=ev_ver_down, expected_sha256=sha_ver_down, ctx=h.runtime()
        )
        self.assertEqual(code, R.EXIT_DOWNGRADE)
        self.assertEqual(res["status"], "refused_downgrade")

        # Marketing version bump 0.2.0 without increasing build 144 -> refused_downgrade (exit 3)
        art_same_b, ev_same_b, sha_same_b = h.stage_release(version="0.2.0", build="144")
        code, res = R.execute_release(
            artifact_path=art_same_b, evidence_path=ev_same_b, expected_sha256=sha_same_b, ctx=h.runtime()
        )
        self.assertEqual(code, R.EXIT_DOWNGRADE)
        self.assertEqual(res["status"], "refused_downgrade")

        # Equal build 144 vs installed 144 -> skipped_equal (exit 0)
        art_eq, ev_eq, sha_eq = h.stage_release(version="0.1.0", build="144")
        code, res = R.execute_release(artifact_path=art_eq, evidence_path=ev_eq, expected_sha256=sha_eq, ctx=h.runtime())
        self.assertEqual(code, R.EXIT_OK, res)
        self.assertEqual(res["status"], "skipped_equal")
        self.assertTrue(res["skipped"])
        self.assertFalse(res["installed"])
        self.assertNotRegex(h.read_log(), r"(?m)^codesign ")
        self.assertNotIn("devicectl device install", h.read_log())

    def test_install_failure_preserves_last_good_and_retry_succeeds_and_lost_reply_replays(self) -> None:
        h = self.make_harness()

        # 1. Install build 145 cleanly (establishes last good result)
        art145, ev145, sha145 = h.stage_release(version="0.1.0", build="145", commit=COMMIT_A)
        code, res145 = R.execute_release(artifact_path=art145, evidence_path=ev145, expected_sha256=sha145, ctx=h.runtime())
        self.assertEqual(code, R.EXIT_OK, res145)
        self.assertEqual(res145["status"], "installed")

        # 2. Attempt build 146 while devicectl install fails -> preserves last_verified_install=145
        art146, ev146, sha146 = h.stage_release(version="0.1.0", build="146", commit=COMMIT_B)
        h.set_fake("install_rc", "1")
        code, res_fail = R.execute_release(artifact_path=art146, evidence_path=ev146, expected_sha256=sha146, ctx=h.runtime())
        self.assertEqual(code, R.EXIT_ERROR)
        self.assertEqual(res_fail["error_code"], "polar_install_failed")
        self.assertTrue(res_fail["last_good_preserved"])
        state_after_fail = json.loads((h.state_dir / "state.json").read_text())
        self.assertEqual(state_after_fail["last_verified_install"]["build_number"], "145")
        self.assertTrue(Path(res145["signed_archive_path"]).is_file())

        # 3. Retry build 146 once Polar is healthy -> installs 146 cleanly
        h.set_fake("install_rc", "0")
        code, res146 = R.execute_release(artifact_path=art146, evidence_path=ev146, expected_sha256=sha146, ctx=h.runtime())
        self.assertEqual(code, R.EXIT_OK, res146)
        self.assertEqual(res146["status"], "installed")
        self.assertEqual(res146["build_number"], "146")

        # 4. Lost-reply retry of exact same build 146 -> idempotent replay without re-signing or re-installing
        h.log_path.write_text("", encoding="utf-8")
        code, res_replay = R.execute_release(artifact_path=art146, evidence_path=ev146, expected_sha256=sha146, ctx=h.runtime())
        self.assertEqual(code, R.EXIT_OK, res_replay)
        self.assertEqual(res_replay["status"], "already_installed")
        self.assertTrue(res_replay["idempotent_replay"])
        self.assertFalse(res_replay["installed"])
        self.assertEqual(res_replay["signed_archive_sha256"], res146["signed_archive_sha256"])
        self.assertNotRegex(h.read_log(), r"(?m)^codesign ")
        self.assertNotIn("devicectl device install", h.read_log())

        # 5. Post-install re-read mismatch (install reported success, Polar still shows 146) -> fail closed
        art147, ev147, sha147 = h.stage_release(version="0.1.0", build="147", commit=COMMIT_B)
        h.set_fake("install_updates_app", "0")
        code, res_reread = R.execute_release(artifact_path=art147, evidence_path=ev147, expected_sha256=sha147, ctx=h.runtime())
        self.assertEqual(code, R.EXIT_ERROR)
        self.assertEqual(res_reread["error_code"], "post_install_verification_failed")
        state_still_146 = json.loads((h.state_dir / "state.json").read_text())
        self.assertEqual(state_still_146["last_verified_install"]["build_number"], "146")

        # Status reflects high-water 147 (from pending_install/last_good_signed) while Polar is still 146
        sc, st_pending = R.execute_status(ctx=h.runtime())
        self.assertEqual(sc, R.EXIT_OK, st_pending)
        self.assertEqual(st_pending["polar_installed_build"], "146")
        self.assertEqual(st_pending["ledger_high_water_build"], "147")
        self.assertEqual(st_pending["pending_install"]["build_number"], "147")

        # 6. Crash-after-install recovery: Polar actually landed 147 while state had pending_install=147
        h.set_polar_app(version="0.1.0", build="147")
        h.log_path.write_text("", encoding="utf-8")
        code, res_rec = R.execute_release(artifact_path=art147, evidence_path=ev147, expected_sha256=sha147, ctx=h.runtime())
        self.assertEqual(code, R.EXIT_OK, res_rec)
        self.assertEqual(res_rec["status"], "already_installed")
        self.assertTrue(res_rec["idempotent_replay"])
        self.assertTrue(res_rec["recovered_from_prior_install"])
        self.assertNotIn("devicectl device install", h.read_log())
        state_now_147 = json.loads((h.state_dir / "state.json").read_text())
        self.assertEqual(state_now_147["last_verified_install"]["build_number"], "147")
        self.assertIsNone(state_now_147["pending_install"])

    def test_concurrent_invocation_fails_closed_on_lock(self) -> None:
        h = self.make_harness()
        h.state_dir.mkdir(mode=0o700, parents=True)
        lock_file = h.state_dir / "lock"
        fd = os.open(lock_file, os.O_RDWR | os.O_CREAT, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            art, ev, sha = h.stage_release()
            code, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
            self.assertEqual(code, R.EXIT_LOCK_BUSY)
            self.assertEqual(res["error_code"], "lock_busy")
        finally:
            fcntl.flock(fd, fcntl.LOCK_UN)
            os.close(fd)

    def test_sealed_environment_blocks_poisoned_caller_env_and_ledger_enforces_monotonicity(self) -> None:
        h = self.make_harness()
        art145, ev145, sha145 = h.stage_release(version="0.1.0", build="145", commit=COMMIT_A)
        poisoned = {
            "DYLD_INSERT_LIBRARIES": "/tmp/evil.dylib",
            "CODESIGN_ALLOCATE": "/tmp/evil-allocate",
            "CONN_IOS_PROFILE": "/tmp/evil.mobileprovision",
            "PYTHONSTARTUP": "/tmp/evil.py",
        }
        old = {k: os.environ.get(k) for k in poisoned}
        try:
            os.environ.update(poisoned)
            code, res = R.execute_release(artifact_path=art145, evidence_path=ev145, expected_sha256=sha145, ctx=h.runtime())
            self.assertEqual(code, R.EXIT_OK, res)
            self.assertNotIn("LEAKED_ENV", h.read_log())
        finally:
            for k, v in old.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v

        # Even if Polar is manually reverted to 144, ledger refuses reusing build 145 with different bytes
        h.set_polar_app(version="0.1.0", build="144")
        art145_diff, ev145_diff, sha145_diff = h.stage_release(version="0.1.0", build="145", commit=COMMIT_B)
        code, res = R.execute_release(
            artifact_path=art145_diff, evidence_path=ev145_diff, expected_sha256=sha145_diff, ctx=h.runtime()
        )
        self.assertEqual(code, R.EXIT_DOWNGRADE)
        self.assertEqual(res["error_code"], "ledger_monotonicity_refused")

    def test_pre_sign_devicectl_timeouts_vs_post_install_timeout_and_codesign_keychain_locked(self) -> None:
        h = self.make_harness()
        art, ev, sha = h.stage_release(version="0.1.0", build="145")

        # 1. Pre-sign devicectl list devices timeout -> devicectl_list_failed (no codesign/install)
        h.set_fake("devices_sleep", "2")
        code, res = R.execute_release(
            artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime(quick_timeout_seconds=1)
        )
        self.assertEqual(code, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "devicectl_list_failed")
        self.assertNotRegex(h.read_log(), r"(?m)^codesign ")
        self.assertNotIn("devicectl device install", h.read_log())

        # 2. Pre-sign devicectl device info apps timeout -> devicectl_info_failed (no codesign/install)
        h.reset_fake_state()
        h.log_path.write_text("", encoding="utf-8")
        h.set_fake("apps_before_sleep", "2")
        code, res = R.execute_release(
            artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime(quick_timeout_seconds=1)
        )
        self.assertEqual(code, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "devicectl_info_failed")
        self.assertNotRegex(h.read_log(), r"(?m)^codesign ")
        self.assertNotIn("devicectl device install", h.read_log())

        # 3. codesign locked keychain (errSecInteractionNotAllowed / User interaction is not allowed)
        #    -> stable `keychain_locked`, zero raw sensitive output leaked, no archive retained/installed
        for apple_msg in (
            f"errSecInteractionNotAllowed: {CANARY_CERT_CN} ({h.cert_sha1})\n",
            f"Warning: User interaction is not allowed. ({CANARY_UDID})\n",
        ):
            h.reset_fake_state()
            h.log_path.write_text("", encoding="utf-8")
            h.set_fake("codesign_sign_rc", "1")
            h.set_fake("codesign_sign_stderr", apple_msg)
            code, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
            self.assertEqual(code, R.EXIT_ERROR)
            self.assertEqual(res["error_code"], "keychain_locked")
            self.assertNotIn("devicectl device install", h.read_log())
            self.assertFalse((h.state_dir / "archives").exists())
            self.assertNotIn("errSecInteractionNotAllowed", json.dumps(res))
            self.assertNotIn("User interaction is not allowed", json.dumps(res))
            self.assert_no_canary_leaks(json.dumps(res), h)

        # 4. Unknown codesign failure -> `codesign_failed` (never reclassified as `keychain_locked`)
        h.reset_fake_state()
        h.set_fake("codesign_sign_rc", "1")
        h.set_fake("codesign_sign_stderr", "CSSMERR_TP_CERT_REVOKED\n")
        code, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(code, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "codesign_failed")
        self.assertNotIn("CSSMERR_TP_CERT_REVOKED", json.dumps(res))

        # 5. Post-install devicectl device info apps timeout -> post_install_verification_failed
        #    (NEVER devicectl_info_failed; preserves separate post-install evidence / pending_install!)
        h.reset_fake_state()
        h.set_fake("apps_after_sleep", "2")
        code, res = R.execute_release(
            artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime(quick_timeout_seconds=1)
        )
        self.assertEqual(code, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "post_install_verification_failed")
        state = json.loads((h.state_dir / "state.json").read_text())
        self.assertIsNone(state["last_verified_install"])
        self.assertEqual(state["pending_install"]["build_number"], "145")

    def test_loads_legacy_v1_state_with_designkit_commit_and_advances_to_v2(self) -> None:
        """Legacy nick state.json entries carrying designkit_commit load cleanly for status and v2 release."""
        h = self.make_harness()
        h.state_dir.mkdir(parents=True, exist_ok=True)
        os.chmod(h.state_dir, 0o700)
        legacy_record = {
            "version": "0.1.0",
            "build_number": "196",
            "commit": COMMIT_A,
            "designkit_commit": "74bd1a005da9718a6f100479e91149bcc96822c1",
            "release_id": f"polar-{COMMIT_A}",
            "unsigned_archive_sha256": "1" * 64,
            "signed_archive_sha256": "2" * 64,
            "signed_archive_path": str(h.state_dir / "archives" / "legacy.zip"),
            "installed_at": (FIXED_NOW - timedelta(days=1)).isoformat(),
        }
        legacy_state = {
            "schema": R.SCHEMA_STATE,
            "last_good_signed": {**legacy_record, "signed_at": legacy_record["installed_at"]},
            "last_verified_install": legacy_record,
            "pending_install": None,
            "operations": {
                f"polar-{COMMIT_A}": {
                    "status": "installed",
                    "unsigned_archive_sha256": "1" * 64,
                    "signed_archive_sha256": "2" * 64,
                    "version": "0.1.0",
                    "build_number": "196",
                    "recorded_at": legacy_record["installed_at"],
                }
            },
        }
        state_path = h.state_dir / "state.json"
        state_path.write_text(json.dumps(legacy_state, indent=2) + "\n", encoding="utf-8")
        os.chmod(state_path, 0o600)
        h.set_polar_app(version="0.1.0", build="196")

        status_rc, status_res = R.execute_status(ctx=h.runtime())
        self.assertEqual(status_rc, R.EXIT_OK, status_res)
        self.assertEqual(status_res["polar_installed_build"], "196")
        self.assertEqual(status_res["ledger_high_water_build"], "196")
        self.assertEqual(
            status_res["last_verified_install"]["designkit_commit"],
            "74bd1a005da9718a6f100479e91149bcc96822c1",
        )

        # Now deliver build 197 using v2 CI-artifact evidence (no designkit_commit)
        art, ev, sha = h.stage_release(version="0.1.0", build="197", commit=COMMIT_B)
        rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=h.runtime())
        self.assertEqual(rc, R.EXIT_OK, res)
        self.assertEqual(res["status"], "installed")
        self.assertEqual(res["build_number"], "197")
        self.assertEqual(res["ci_artifact_id"], CI_ARTIFACT_ID)
        self.assertEqual(res["ci_unsigned_sha256"], CI_UNSIGNED_SHA_A)
        self.assertNotIn("designkit_commit", res)

    def test_cli_exposes_no_developer_bypass_or_override_flags(self) -> None:
        parser = R.build_parser()
        for bad_flag in (
            "--profile",
            "--entitlements",
            "--identity",
            "--device",
            "--udid",
            "--force",
            "--rehearse",
            "--allow-downgrade",
            "--skip-verify",
            "--no-install",
            "--launch",
            "--upload",
        ):
            with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as ctx:
                parser.parse_args([
                    "release",
                    "--artifact", "/tmp/a.zip",
                    "--evidence", "/tmp/e.json",
                    "--expected-sha256", "a" * 64,
                    bad_flag,
                ])
            self.assertNotEqual(ctx.exception.code, 0, bad_flag)


class TestOperatorAppexPolarRelease(unittest.TestCase):
    """Tests for multi-app `--app operator` with nested `.appex` extensions."""

    def make_operator_harness(self) -> tuple[OfflineHarness, Path, Path, Path]:
        tmp = tempfile.mkdtemp(prefix="op-ios-release-test.")
        self.addCleanup(shutil.rmtree, tmp, True)
        h = OfflineHarness(Path(tmp))
        op_cfg = h.home / ".config" / "operator-ios-signing"
        op_state = h.home / ".local" / "state" / "operator-ios-signing"
        op_cfg.mkdir(parents=True, mode=0o700)
        os.chmod(op_cfg, 0o700)
        op_state.mkdir(parents=True, mode=0o700)
        os.chmod(op_state, 0o700)
        shared_pin = h.config_dir / "polar-device.json"

        op = R.OPERATOR_PROFILE
        self._write_target_material(
            h, op_cfg, op.bundle_id, op.outer_profile_filename, op.outer_xcent_filename, op.required_app_groups
        )
        for ext in op.extensions:
            self._write_target_material(
                h, op_cfg, ext.bundle_id, ext.profile_filename, ext.xcent_filename, ext.required_app_groups
            )

        # Install per-bundle-id -dvv outputs so both extensions and outer app verify cleanly.
        for bid, exe in (
            (op.bundle_id, op.executable_name),
            (R.OPERATOR_KEYBOARD_EXT.bundle_id, R.OPERATOR_KEYBOARD_EXT.executable_name),
            (R.OPERATOR_RECORDING_EXT.bundle_id, R.OPERATOR_RECORDING_EXT.executable_name),
        ):
            h.set_fake(
                f"codesign_dvv_{bid}",
                "\n".join([
                    f"Executable=/tmp/{exe}",
                    f"Identifier={bid}",
                    "Format=app bundle with Mach-O thin (arm64)",
                    f"Authority={CANARY_CERT_CN}",
                    "Authority=Apple Worldwide Developer Relations Certification Authority",
                    "Authority=Apple Root CA",
                    f"TeamIdentifier={R.TEAM_ID}",
                ]) + "\n",
            )

        # Polar currently has Operator 0.1.0 build 45 installed.
        h.set_fake(
            "polar_apps.json",
            json.dumps({
                "info": {"outcome": "success"},
                "result": {
                    "deviceIdentifier": CANARY_CORE_ID,
                    "matchingBundleIdentifier": op.bundle_id,
                    "apps": [{
                        "bundleIdentifier": op.bundle_id,
                        "version": "0.1.0",
                        "bundleVersion": "45",
                        "builtByDeveloper": True,
                        "name": "Operator",
                    }],
                },
            }),
        )
        return h, op_cfg, op_state, shared_pin

    def _write_target_material(
        self,
        h: OfflineHarness,
        op_cfg: Path,
        bundle_id: str,
        profile_filename: str,
        xcent_filename: str,
        app_groups: tuple[str, ...],
        *,
        profile_overrides: dict[str, object] | None = None,
        xcent_override: dict[str, object] | None = None,
    ) -> None:
        app_ident = f"{R.TEAM_ID}.{bundle_id}"
        xcent = xcent_override if xcent_override is not None else {
            "application-identifier": app_ident,
            "com.apple.developer.team-identifier": R.TEAM_ID,
            "keychain-access-groups": [app_ident],
            **({"com.apple.security.application-groups": list(app_groups)} if app_groups else {}),
        }
        xcent_path = op_cfg / xcent_filename
        xcent_path.write_bytes(plistlib.dumps(xcent, fmt=plistlib.FMT_XML))
        os.chmod(xcent_path, 0o600)

        p_ent: dict[str, object] = {
            "application-identifier": app_ident,
            "com.apple.developer.team-identifier": R.TEAM_ID,
            "keychain-access-groups": [f"{R.TEAM_ID}.*", "com.apple.token"],
            "get-task-allow": True,
        }
        if app_groups:
            p_ent["com.apple.security.application-groups"] = list(app_groups)
        profile_payload: dict[str, object] = {
            "AppIDName": f"XC {bundle_id}",
            "ApplicationIdentifierPrefix": [R.TEAM_ID],
            "CreationDate": FIXED_NOW - timedelta(days=5),
            "ExpirationDate": FIXED_NOW + timedelta(days=300),
            "Name": f"Canary Profile {bundle_id}",
            "Platform": ["iOS"],
            "ProvisionedDevices": [CANARY_UDID],
            "TeamIdentifier": [R.TEAM_ID],
            "UUID": CANARY_PROFILE_UUID,
            "DeveloperCertificates": [h.cert_der],
            "Entitlements": p_ent,
        }
        if profile_overrides:
            profile_payload.update(profile_overrides)
        xml = plistlib.dumps(profile_payload, fmt=plistlib.FMT_XML)
        prof_path = op_cfg / profile_filename
        prof_path.write_bytes(b"CMS-HEADER" + xml + b"CMS-FOOTER")
        os.chmod(prof_path, 0o600)

    def _op_runtime(self, h: OfflineHarness, op_cfg: Path, op_state: Path, shared_pin: Path) -> R.RuntimeConfig:
        base = h.runtime()
        return R.RuntimeConfig(
            platform=base.platform,
            uid=base.uid,
            home=base.home,
            config_dir=op_cfg,
            state_dir=op_state,
            polar_pin_path=shared_pin,
            lock_path=h.state_dir / "lock",
            login_keychain=base.login_keychain,
            temp_parent=base.temp_parent,
            codesign_bin=base.codesign_bin,
            security_bin=base.security_bin,
            ditto_bin=base.ditto_bin,
            xcrun_bin=base.xcrun_bin,
            scutil_bin=base.scutil_bin,
            sysctl_bin=base.sysctl_bin,
            hostname_bin=base.hostname_bin,
            now_utc=base.now_utc,
            quick_timeout_seconds=base.quick_timeout_seconds,
            extra_subprocess_env=base.extra_subprocess_env,
        )

    def _stage_operator_release(
        self,
        h: OfflineHarness,
        *,
        version: str = "0.1.0",
        build: str = "46",
        kb_build: str | None = None,
        rec_build: str | None = None,
        kb_point: str = "com.apple.keyboard-service",
        include_rec: bool = True,
        extra_members: list[dict[str, object]] | None = None,
    ) -> tuple[Path, Path, str]:
        outer_plist = plistlib.dumps({
            "CFBundleDisplayName": "Operator",
            "CFBundleExecutable": "Operator",
            "CFBundleIdentifier": "com.nckrtl.operator.ios",
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": version,
            "CFBundleVersion": build,
            "CFBundleSupportedPlatforms": ["iPhoneOS"],
            "DTPlatformName": "iphoneos",
            "UIDeviceFamily": [1, 2],
            "OperatorCommit": COMMIT_A,
        }, fmt=plistlib.FMT_BINARY)
        kb_plist = plistlib.dumps({
            "CFBundleDisplayName": "Operator",
            "CFBundleExecutable": "OperatorKeyboard",
            "CFBundleIdentifier": "com.nckrtl.operator.ios.keyboard",
            "CFBundlePackageType": "XPC!",
            "CFBundleShortVersionString": version,
            "CFBundleVersion": kb_build if kb_build is not None else build,
            "NSExtension": {"NSExtensionPointIdentifier": kb_point},
        }, fmt=plistlib.FMT_BINARY)
        rec_plist = plistlib.dumps({
            "CFBundleDisplayName": "Operator",
            "CFBundleExecutable": "OperatorRecording",
            "CFBundleIdentifier": "com.nckrtl.operator.ios.recording",
            "CFBundlePackageType": "XPC!",
            "CFBundleShortVersionString": version,
            "CFBundleVersion": rec_build if rec_build is not None else build,
            "NSExtension": {"NSExtensionPointIdentifier": "com.apple.widgetkit-extension"},
        }, fmt=plistlib.FMT_BINARY)

        members: list[dict[str, object]] = [
            {"path": "Operator.app", "type": "dir", "mode": 0o755},
            {"path": "Operator.app/Info.plist", "type": "file", "mode": 0o644, "data": outer_plist},
            {"path": "Operator.app/Operator", "type": "file", "mode": 0o755, "data": h.unsigned_macho},
            {"path": "Operator.app/DesignKit_DesignKit.bundle", "type": "dir", "mode": 0o755},
            {"path": "Operator.app/DesignKit_DesignKit.bundle/tokens.json", "type": "file", "mode": 0o644, "data": b'{"ok":true}'},
            {"path": "Operator.app/PlugIns", "type": "dir", "mode": 0o755},
            {"path": "Operator.app/PlugIns/OperatorKeyboard.appex", "type": "dir", "mode": 0o755},
            {"path": "Operator.app/PlugIns/OperatorKeyboard.appex/Info.plist", "type": "file", "mode": 0o644, "data": kb_plist},
            {"path": "Operator.app/PlugIns/OperatorKeyboard.appex/OperatorKeyboard", "type": "file", "mode": 0o755, "data": h.unsigned_macho},
        ]
        if include_rec:
            members.extend([
                {"path": "Operator.app/PlugIns/OperatorRecording.appex", "type": "dir", "mode": 0o755},
                {"path": "Operator.app/PlugIns/OperatorRecording.appex/Info.plist", "type": "file", "mode": 0o644, "data": rec_plist},
                {"path": "Operator.app/PlugIns/OperatorRecording.appex/OperatorRecording", "type": "file", "mode": 0o755, "data": h.unsigned_macho},
            ])
        if extra_members:
            members.extend(extra_members)

        zip_bytes = build_unix_zip(members)
        files = []
        for m in members:
            if m["type"] != "file":
                continue
            raw = m.get("data", b"")
            b = raw.encode("utf-8") if isinstance(raw, str) else bytes(raw)  # type: ignore[arg-type]
            files.append({
                "path": m["path"],
                "sha256": hashlib.sha256(b).hexdigest(),
                "size_bytes": len(b),
                "mode": f"{int(m.get('mode', 0o644)):04o}",  # type: ignore[arg-type]
            })
        ev = {
            "schema": R.SCHEMA_EVIDENCE,
            "app": "operator",
            "release_id": f"polar-operator-{COMMIT_A}",
            "created_at": (FIXED_NOW - timedelta(minutes=5)).isoformat().replace("+00:00", "Z"),
            "source": {
                "repository": "hardimpactdev/operator",
                "ref": R.ALLOWED_REF,
                "commit": COMMIT_A,
                "scheme": "Operator",
                "configuration": R.ALLOWED_CONFIGURATION,
                "project_path": "ios/Operator.xcodeproj",
                "ci_artifact_id": CI_ARTIFACT_ID,
                "ci_unsigned_sha256": CI_UNSIGNED_SHA_A,
                "build_host": "ci-run-77777-attempt-1",
            },
            "checks": {
                "ci_verified": True,
                "ci_workflow": R.ALLOWED_CI_WORKFLOW,
                "ci_run_id": 77777,
                "ci_run_attempt": 1,
                "ci_head_sha": COMMIT_A,
                "xcode_tests_passed": True,
                "required_checks_passed": True,
            },
            "artifact": {
                "filename": f"Operator-{version}-{build}-unsigned.zip",
                "bundle_name": "Operator.app",
                "bundle_id": "com.nckrtl.operator.ios",
                "marketing_version": version,
                "build_number": build,
                "sha256": hashlib.sha256(zip_bytes).hexdigest(),
                "size_bytes": len(zip_bytes),
                "signed": False,
                "files": files,
            },
        }
        art_path = h.stage_in / f"Operator-{version}-{build}-{os.urandom(3).hex()}-unsigned.zip"
        ev_path = h.stage_in / f"op-evidence-{version}-{build}-{os.urandom(3).hex()}.json"
        art_path.write_bytes(zip_bytes)
        ev_path.write_text(json.dumps(ev, indent=2), encoding="utf-8")
        os.chmod(art_path, 0o600)
        os.chmod(ev_path, 0o600)
        return art_path, ev_path, hashlib.sha256(zip_bytes).hexdigest()

    def test_operator_inside_out_signing_verification_and_status(self) -> None:
        h, op_cfg, op_state, shared_pin = self.make_operator_harness()
        ctx = self._op_runtime(h, op_cfg, op_state, shared_pin)

        st_rc, st_res = R.execute_status(ctx=ctx, app_slug="operator")
        self.assertEqual(st_rc, R.EXIT_OK, st_res)
        self.assertEqual(st_res["app"], "operator")
        self.assertEqual(st_res["bundle_id"], "com.nckrtl.operator.ios")
        self.assertEqual(st_res["polar_installed_build"], "45")

        art, ev, sha = self._stage_operator_release(h, version="0.1.0", build="46")
        rc, res = R.execute_release(
            artifact_path=art,
            evidence_path=ev,
            expected_sha256=sha,
            ctx=ctx,
            app_slug="operator",
        )
        self.assertEqual(rc, R.EXIT_OK, res)
        self.assertEqual(res["status"], "installed")
        self.assertEqual(res["bundle_id"], "com.nckrtl.operator.ios")
        self.assertEqual(res["build_number"], "46")
        self.assertFalse(res["app_launched"])

        # Verify inside-out signing order: Keyboard.appex -> Recording.appex -> Operator.app
        sign_lines = [
            line for line in h.read_log().splitlines()
            if line.startswith("codesign --force --sign ")
        ]
        self.assertEqual(len(sign_lines), 3, sign_lines)
        self.assertTrue(sign_lines[0].endswith("/PlugIns/OperatorKeyboard.appex"), sign_lines)
        self.assertIn('identifier "com.nckrtl.operator.ios.keyboard"', sign_lines[0])
        self.assertTrue(sign_lines[1].endswith("/PlugIns/OperatorRecording.appex"), sign_lines)
        self.assertIn('identifier "com.nckrtl.operator.ios.recording"', sign_lines[1])
        self.assertTrue(sign_lines[2].endswith("/Operator.app"), sign_lines)
        self.assertIn('identifier "com.nckrtl.operator.ios"', sign_lines[2])

        # Verify per-app state isolation (Commander state untouched, Operator state updated).
        self.assertFalse((h.state_dir / "state.json").exists())
        op_ledger = json.loads((op_state / "state.json").read_text())
        self.assertEqual(op_ledger["last_verified_install"]["build_number"], "46")

    def test_operator_missing_profile_fails_cleanly_with_actionable_error(self) -> None:
        h, op_cfg, op_state, shared_pin = self.make_operator_harness()
        (op_cfg / "operator-recording.mobileprovision").unlink()
        ctx = self._op_runtime(h, op_cfg, op_state, shared_pin)

        st_rc, st_res = R.execute_status(ctx=ctx, app_slug="operator")
        self.assertEqual(st_rc, R.EXIT_ERROR)
        self.assertEqual(st_res["error_code"], "profile_missing")
        self.assertIn("operator-recording.mobileprovision", st_res["message"])
        self.assertIn("operator-ios-signing", st_res["message"])

        art, ev, sha = self._stage_operator_release(h)
        rc, res = R.execute_release(
            artifact_path=art,
            evidence_path=ev,
            expected_sha256=sha,
            ctx=ctx,
            app_slug="operator",
        )
        self.assertEqual(rc, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "profile_missing")
        self.assertNotIn("codesign", h.read_log())
        self.assertNotIn("devicectl", h.read_log())

    def test_operator_rejects_appex_version_drift_undeclared_appex_and_bad_entitlements(self) -> None:
        h, op_cfg, op_state, shared_pin = self.make_operator_harness()
        ctx = self._op_runtime(h, op_cfg, op_state, shared_pin)

        # 1. Version parity violation on OperatorKeyboard.appex
        art, ev, sha = self._stage_operator_release(h, build="46", kb_build="45")
        rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="operator")
        self.assertEqual(rc, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "info_plist_mismatch")

        # 2. Wrong extension point identifier
        art, ev, sha = self._stage_operator_release(h, kb_point="com.apple.share-services")
        rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="operator")
        self.assertEqual(rc, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "info_plist_mismatch")

        # 3. Missing declared OperatorRecording.appex
        art, ev, sha = self._stage_operator_release(h, include_rec=False)
        rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="operator")
        self.assertEqual(rc, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "archive_incomplete")

        # 4. Undeclared PlugIns/Evil.appex
        art, ev, sha = self._stage_operator_release(h, extra_members=[
            {"path": "Operator.app/PlugIns/Evil.appex", "type": "dir", "mode": 0o755},
            {"path": "Operator.app/PlugIns/Evil.appex/Info.plist", "type": "file", "mode": 0o644, "data": b"x"},
        ])
        rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="operator")
        self.assertEqual(rc, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "nested_code_refused")

        # 5. Mach-O smuggled into top-level DesignKit_DesignKit.bundle
        art, ev, sha = self._stage_operator_release(h, extra_members=[
            {"path": "Operator.app/DesignKit_DesignKit.bundle/smuggled", "type": "file", "mode": 0o644, "data": h.unsigned_macho},
        ])
        rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="operator")
        self.assertEqual(rc, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "nested_code_refused")

        # 6. Nested .bundle inside .appex refused
        art, ev, sha = self._stage_operator_release(h, extra_members=[
            {"path": "Operator.app/PlugIns/OperatorKeyboard.appex/Inner.bundle", "type": "dir", "mode": 0o755},
            {"path": "Operator.app/PlugIns/OperatorKeyboard.appex/Inner.bundle/data.bin", "type": "file", "mode": 0o644, "data": b"x"},
        ])
        rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="operator")
        self.assertEqual(rc, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "nested_code_refused")

        # 6b. Nested _CodeSignature inside .appex subdirectory refused in BOTH unsigned and post-sign modes
        nested_sig_path = "Operator.app/PlugIns/OperatorKeyboard.appex/Resources/_CodeSignature/CodeResources"
        art, ev, sha = self._stage_operator_release(h, extra_members=[
            {"path": "Operator.app/PlugIns/OperatorKeyboard.appex/Resources", "type": "dir", "mode": 0o755},
            {"path": "Operator.app/PlugIns/OperatorKeyboard.appex/Resources/_CodeSignature", "type": "dir", "mode": 0o755},
            {"path": nested_sig_path, "type": "file", "mode": 0o644, "data": b"<plist/>"},
        ])
        rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="operator")
        self.assertEqual(rc, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "archive_unsafe")

        # Post-sign member policy still allows top-level .appex/_CodeSignature/CodeResources
        # while rejecting nested Resources/_CodeSignature/CodeResources.
        R._validate_bundle_member_policy(
            "Operator.app/PlugIns/OperatorKeyboard.appex/_CodeSignature/CodeResources",
            "file",
            0o644,
            b"<plist/>",
            allow_signed_artifacts=True,
            app=R.OPERATOR_PROFILE,
        )
        for allow_signed in (False, True):
            with self.assertRaises(R.ReleaseError) as cm:
                R._validate_bundle_member_policy(
                    nested_sig_path,
                    "file",
                    0o644,
                    b"<plist/>",
                    allow_signed_artifacts=allow_signed,
                    app=R.OPERATOR_PROFILE,
                )
            self.assertEqual(cm.exception.code, "archive_unsafe")

        # 7. Operator-Release.xcent with get-task-allow=False or aps-environment refused
        art, ev, sha = self._stage_operator_release(h)
        self._write_target_material(
            h, op_cfg, R.OPERATOR_PROFILE.bundle_id, R.OPERATOR_PROFILE.outer_profile_filename,
            R.OPERATOR_PROFILE.outer_xcent_filename, R.OPERATOR_PROFILE.required_app_groups,
            xcent_override={
                "application-identifier": R.OPERATOR_PROFILE.app_identifier,
                "com.apple.developer.team-identifier": R.TEAM_ID,
                "keychain-access-groups": [R.OPERATOR_PROFILE.app_identifier],
                "com.apple.security.application-groups": ["group.com.nckrtl.operator"],
                "get-task-allow": False,
            },
        )
        rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="operator")
        self.assertEqual(rc, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "entitlements_refused")

        # 8. Shared Polar lock held by Commander blocks Operator
        self._write_target_material(
            h, op_cfg, R.OPERATOR_PROFILE.bundle_id, R.OPERATOR_PROFILE.outer_profile_filename,
            R.OPERATOR_PROFILE.outer_xcent_filename, R.OPERATOR_PROFILE.required_app_groups,
        )
        h.state_dir.mkdir(parents=True, exist_ok=True)
        os.chmod(h.state_dir, 0o700)
        lock_fd = os.open(h.state_dir / "lock", os.O_RDWR | os.O_CREAT, 0o600)
        try:
            fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="operator")
            self.assertEqual(rc, R.EXIT_LOCK_BUSY)
            self.assertEqual(res["error_code"], "lock_busy")
        finally:
            fcntl.flock(lock_fd, fcntl.LOCK_UN)
            os.close(lock_fd)


class TestVaultAppexPolarRelease(unittest.TestCase):
    """Tests for multi-app `--app vault` with AutoFill + Safari extensions, shared keychain group,
    autofill-credential-provider entitlement, DesignKit resource bundles, and strict Safari JS."""

    def make_vault_harness(self) -> tuple[OfflineHarness, Path, Path, Path]:
        tmp = tempfile.mkdtemp(prefix="vault-ios-release-test.")
        self.addCleanup(shutil.rmtree, tmp, True)
        h = OfflineHarness(Path(tmp))
        v_cfg = h.home / ".config" / "vault-ios-signing"
        v_state = h.home / ".local" / "state" / "vault-ios-signing"
        v_cfg.mkdir(parents=True, mode=0o700)
        os.chmod(v_cfg, 0o700)
        v_state.mkdir(parents=True, mode=0o700)
        os.chmod(v_state, 0o700)
        shared_pin = h.config_dir / "polar-device.json"

        vp = R.VAULT_PROFILE
        self._write_target_material(
            h,
            v_cfg,
            vp.bundle_id,
            vp.outer_profile_filename,
            vp.outer_xcent_filename,
            vp.required_app_groups,
            vp.effective_keychain_access_groups(),
            vp.requires_autofill_credential_provider,
        )
        for ext in vp.extensions:
            self._write_target_material(
                h,
                v_cfg,
                ext.bundle_id,
                ext.profile_filename,
                ext.xcent_filename,
                ext.required_app_groups,
                ext.effective_keychain_access_groups(),
                ext.requires_autofill_credential_provider,
            )

        for bid, exe in (
            (vp.bundle_id, vp.executable_name),
            (R.VAULT_AUTOFILL_EXT.bundle_id, R.VAULT_AUTOFILL_EXT.executable_name),
            (R.VAULT_SAFARI_EXT.bundle_id, R.VAULT_SAFARI_EXT.executable_name),
        ):
            h.set_fake(
                f"codesign_dvv_{bid}",
                "\n".join([
                    f"Executable=/tmp/{exe}",
                    f"Identifier={bid}",
                    "Format=app bundle with Mach-O thin (arm64)",
                    f"Authority={CANARY_CERT_CN}",
                    "Authority=Apple Worldwide Developer Relations Certification Authority",
                    "Authority=Apple Root CA",
                    f"TeamIdentifier={R.TEAM_ID}",
                ]) + "\n",
            )

        # Polar currently has Vault 0.36.6 build 139 installed.
        h.set_fake(
            "polar_apps.json",
            json.dumps({
                "info": {"outcome": "success"},
                "result": {
                    "deviceIdentifier": CANARY_CORE_ID,
                    "matchingBundleIdentifier": vp.bundle_id,
                    "apps": [{
                        "bundleIdentifier": vp.bundle_id,
                        "version": "0.36.6",
                        "bundleVersion": "139",
                        "builtByDeveloper": True,
                        "name": "Vault",
                    }],
                },
            }),
        )
        return h, v_cfg, v_state, shared_pin

    def _write_target_material(
        self,
        h: OfflineHarness,
        v_cfg: Path,
        bundle_id: str,
        profile_filename: str,
        xcent_filename: str,
        app_groups: tuple[str, ...],
        keychain_groups: tuple[str, ...],
        autofill_provider: bool,
        *,
        profile_entitlements_override: dict[str, object] | None = None,
        xcent_override: dict[str, object] | None = None,
    ) -> None:
        app_ident = f"{R.TEAM_ID}.{bundle_id}"
        xcent: dict[str, object] = (
            dict(xcent_override)
            if xcent_override is not None
            else {
                "application-identifier": app_ident,
                "com.apple.developer.team-identifier": R.TEAM_ID,
                "keychain-access-groups": list(keychain_groups),
                **({"com.apple.security.application-groups": list(app_groups)} if app_groups else {}),
                **(
                    {R.AUTOFILL_CREDENTIAL_PROVIDER_ENTITLEMENT: True}
                    if autofill_provider
                    else {}
                ),
            }
        )
        xcent_path = v_cfg / xcent_filename
        xcent_path.write_bytes(plistlib.dumps(xcent, fmt=plistlib.FMT_XML))
        os.chmod(xcent_path, 0o600)

        p_ent: dict[str, object] = (
            dict(profile_entitlements_override)
            if profile_entitlements_override is not None
            else {
                "application-identifier": app_ident,
                "com.apple.developer.team-identifier": R.TEAM_ID,
                "keychain-access-groups": [f"{R.TEAM_ID}.*", "com.apple.token"],
                "get-task-allow": True,
                **({"com.apple.security.application-groups": list(app_groups)} if app_groups else {}),
                **(
                    {R.AUTOFILL_CREDENTIAL_PROVIDER_ENTITLEMENT: True}
                    if autofill_provider
                    else {}
                ),
            }
        )
        profile_payload: dict[str, object] = {
            "AppIDName": f"XC {bundle_id}",
            "ApplicationIdentifierPrefix": [R.TEAM_ID],
            "CreationDate": FIXED_NOW - timedelta(days=5),
            "ExpirationDate": FIXED_NOW + timedelta(days=300),
            "Name": f"Canary Profile {bundle_id}",
            "Platform": ["iOS"],
            "ProvisionedDevices": [CANARY_UDID],
            "TeamIdentifier": [R.TEAM_ID],
            "UUID": CANARY_PROFILE_UUID,
            "DeveloperCertificates": [h.cert_der],
            "Entitlements": p_ent,
        }
        xml = plistlib.dumps(profile_payload, fmt=plistlib.FMT_XML)
        prof_path = v_cfg / profile_filename
        prof_path.write_bytes(b"CMS-HEADER" + xml + b"CMS-FOOTER")
        os.chmod(prof_path, 0o600)

    def _vault_runtime(self, h: OfflineHarness, v_cfg: Path, v_state: Path, shared_pin: Path) -> R.RuntimeConfig:
        base = h.runtime()
        return R.RuntimeConfig(
            platform=base.platform,
            uid=base.uid,
            home=base.home,
            config_dir=v_cfg,
            state_dir=v_state,
            polar_pin_path=shared_pin,
            lock_path=h.state_dir / "lock",
            login_keychain=base.login_keychain,
            temp_parent=base.temp_parent,
            codesign_bin=base.codesign_bin,
            security_bin=base.security_bin,
            ditto_bin=base.ditto_bin,
            xcrun_bin=base.xcrun_bin,
            scutil_bin=base.scutil_bin,
            sysctl_bin=base.sysctl_bin,
            hostname_bin=base.hostname_bin,
            now_utc=base.now_utc,
            quick_timeout_seconds=base.quick_timeout_seconds,
            extra_subprocess_env=base.extra_subprocess_env,
        )

    def _stage_vault_release(
        self,
        h: OfflineHarness,
        *,
        version: str = "0.36.6",
        build: str = "140",
        outer_kc_group: str | None = "9SVJ4SYB9B.com.nckrtl.vault.shared",
        autofill_kc_group: str | None = "9SVJ4SYB9B.com.nckrtl.vault.shared",
        safari_kc_group: str | None = "9SVJ4SYB9B.com.nckrtl.vault.shared",
        extra_members: list[dict[str, object]] | None = None,
    ) -> tuple[Path, Path, str]:
        outer_dict: dict[str, object] = {
            "CFBundleDisplayName": "Vault",
            "CFBundleExecutable": "Vault",
            "CFBundleIdentifier": "com.nckrtl.vault",
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": version,
            "CFBundleVersion": build,
            "CFBundleSupportedPlatforms": ["iPhoneOS"],
            "DTPlatformName": "iphoneos",
            "UIDeviceFamily": [1, 2],
            "VaultCommit": COMMIT_A,
        }
        if outer_kc_group is not None:
            outer_dict["VaultKeychainGroup"] = outer_kc_group
        autofill_dict: dict[str, object] = {
            "CFBundleDisplayName": "Vault",
            "CFBundleExecutable": "VaultAutoFill",
            "CFBundleIdentifier": "com.nckrtl.vault.autofill",
            "CFBundlePackageType": "XPC!",
            "CFBundleShortVersionString": version,
            "CFBundleVersion": build,
            "NSExtension": {
                "NSExtensionPointIdentifier": "com.apple.authentication-services-credential-provider-ui",
            },
        }
        if autofill_kc_group is not None:
            autofill_dict["VaultKeychainGroup"] = autofill_kc_group
        safari_dict: dict[str, object] = {
            "CFBundleDisplayName": "Vault",
            "CFBundleExecutable": "VaultSafari",
            "CFBundleIdentifier": "com.nckrtl.vault.safari",
            "CFBundlePackageType": "XPC!",
            "CFBundleShortVersionString": version,
            "CFBundleVersion": build,
            "NSExtension": {
                "NSExtensionPointIdentifier": "com.apple.Safari.web-extension",
            },
        }
        if safari_kc_group is not None:
            safari_dict["VaultKeychainGroup"] = safari_kc_group

        members: list[dict[str, object]] = [
            {"path": "Vault.app", "type": "dir", "mode": 0o755},
            {"path": "Vault.app/Info.plist", "type": "file", "mode": 0o644, "data": plistlib.dumps(outer_dict, fmt=plistlib.FMT_BINARY)},
            {"path": "Vault.app/Vault", "type": "file", "mode": 0o755, "data": h.unsigned_macho},
            {"path": "Vault.app/DesignKit_DesignKit.bundle", "type": "dir", "mode": 0o755},
            {"path": "Vault.app/DesignKit_DesignKit.bundle/tokens.json", "type": "file", "mode": 0o644, "data": b'{"ok":true}'},
            {"path": "Vault.app/PlugIns", "type": "dir", "mode": 0o755},
            {"path": "Vault.app/PlugIns/VaultAutoFill.appex", "type": "dir", "mode": 0o755},
            {"path": "Vault.app/PlugIns/VaultAutoFill.appex/Info.plist", "type": "file", "mode": 0o644, "data": plistlib.dumps(autofill_dict, fmt=plistlib.FMT_BINARY)},
            {"path": "Vault.app/PlugIns/VaultAutoFill.appex/VaultAutoFill", "type": "file", "mode": 0o755, "data": h.unsigned_macho},
            {"path": "Vault.app/PlugIns/VaultAutoFill.appex/DesignKit_DesignKit.bundle", "type": "dir", "mode": 0o755},
            {"path": "Vault.app/PlugIns/VaultAutoFill.appex/DesignKit_DesignKit.bundle/tokens.json", "type": "file", "mode": 0o644, "data": b'{"ext":"autofill"}'},
            {"path": "Vault.app/PlugIns/VaultSafari.appex", "type": "dir", "mode": 0o755},
            {"path": "Vault.app/PlugIns/VaultSafari.appex/Info.plist", "type": "file", "mode": 0o644, "data": plistlib.dumps(safari_dict, fmt=plistlib.FMT_BINARY)},
            {"path": "Vault.app/PlugIns/VaultSafari.appex/VaultSafari", "type": "file", "mode": 0o755, "data": h.unsigned_macho},
            {"path": "Vault.app/PlugIns/VaultSafari.appex/DesignKit_DesignKit.bundle", "type": "dir", "mode": 0o755},
            {"path": "Vault.app/PlugIns/VaultSafari.appex/DesignKit_DesignKit.bundle/tokens.json", "type": "file", "mode": 0o644, "data": b'{"ext":"safari"}'},
            {"path": "Vault.app/PlugIns/VaultSafari.appex/background.js", "type": "file", "mode": 0o644, "data": b"console.log('bg');\n"},
            {"path": "Vault.app/PlugIns/VaultSafari.appex/content.js", "type": "file", "mode": 0o644, "data": b"console.log('ct');\n"},
            {"path": "Vault.app/PlugIns/VaultSafari.appex/inline.js", "type": "file", "mode": 0o644, "data": b"console.log('in');\n"},
            {"path": "Vault.app/PlugIns/VaultSafari.appex/picker.js", "type": "file", "mode": 0o644, "data": b"console.log('pk');\n"},
            {"path": "Vault.app/PlugIns/VaultSafari.appex/setup.js", "type": "file", "mode": 0o644, "data": b"console.log('su');\n"},
        ]
        if extra_members:
            members.extend(extra_members)

        zip_bytes = build_unix_zip(members)
        files = []
        for m in members:
            if m["type"] != "file":
                continue
            raw = m.get("data", b"")
            b = raw.encode("utf-8") if isinstance(raw, str) else bytes(raw)  # type: ignore[arg-type]
            files.append({
                "path": m["path"],
                "sha256": hashlib.sha256(b).hexdigest(),
                "size_bytes": len(b),
                "mode": f"{int(m.get('mode', 0o644)):04o}",  # type: ignore[arg-type]
            })
        ev = {
            "schema": R.SCHEMA_EVIDENCE,
            "app": "vault",
            "release_id": f"polar-vault-{COMMIT_A}",
            "created_at": (FIXED_NOW - timedelta(minutes=5)).isoformat().replace("+00:00", "Z"),
            "source": {
                "repository": "hardimpactdev/vault",
                "ref": R.ALLOWED_REF,
                "commit": COMMIT_A,
                "scheme": "Vault",
                "configuration": R.ALLOWED_CONFIGURATION,
                "project_path": "Vault.xcodeproj",
                "ci_artifact_id": CI_ARTIFACT_ID,
                "ci_unsigned_sha256": CI_UNSIGNED_SHA_A,
                "build_host": "ci-run-88888-attempt-1",
            },
            "checks": {
                "ci_verified": True,
                "ci_workflow": R.ALLOWED_CI_WORKFLOW,
                "ci_run_id": 88888,
                "ci_run_attempt": 1,
                "ci_head_sha": COMMIT_A,
                "xcode_tests_passed": True,
                "required_checks_passed": True,
            },
            "artifact": {
                "filename": f"Vault-{version}-{build}-unsigned.zip",
                "bundle_name": "Vault.app",
                "bundle_id": "com.nckrtl.vault",
                "marketing_version": version,
                "build_number": build,
                "sha256": hashlib.sha256(zip_bytes).hexdigest(),
                "size_bytes": len(zip_bytes),
                "signed": False,
                "files": files,
            },
        }
        art_path = h.stage_in / f"Vault-{version}-{build}-{os.urandom(3).hex()}-unsigned.zip"
        ev_path = h.stage_in / f"vault-evidence-{version}-{build}-{os.urandom(3).hex()}.json"
        art_path.write_bytes(zip_bytes)
        ev_path.write_text(json.dumps(ev, indent=2), encoding="utf-8")
        os.chmod(art_path, 0o600)
        os.chmod(ev_path, 0o600)
        return art_path, ev_path, hashlib.sha256(zip_bytes).hexdigest()

    def test_vault_inside_out_signing_verification_and_status(self) -> None:
        h, v_cfg, v_state, shared_pin = self.make_vault_harness()
        ctx = self._vault_runtime(h, v_cfg, v_state, shared_pin)

        st_rc, st_res = R.execute_status(ctx=ctx, app_slug="vault")
        self.assertEqual(st_rc, R.EXIT_OK, st_res)
        self.assertEqual(st_res["app"], "vault")
        self.assertEqual(st_res["bundle_id"], "com.nckrtl.vault")
        self.assertEqual(st_res["polar_installed_build"], "139")

        art, ev, sha = self._stage_vault_release(h, version="0.36.6", build="140")
        rc, res = R.execute_release(
            artifact_path=art,
            evidence_path=ev,
            expected_sha256=sha,
            ctx=ctx,
            app_slug="vault",
        )
        self.assertEqual(rc, R.EXIT_OK, res)
        self.assertEqual(res["status"], "installed")
        self.assertEqual(res["bundle_id"], "com.nckrtl.vault")
        self.assertEqual(res["build_number"], "140")
        self.assertFalse(res["app_launched"])

        sign_lines = [
            line for line in h.read_log().splitlines()
            if line.startswith("codesign --force --sign ")
        ]
        self.assertEqual(len(sign_lines), 3, sign_lines)
        self.assertTrue(sign_lines[0].endswith("/PlugIns/VaultAutoFill.appex"), sign_lines)
        self.assertIn('identifier "com.nckrtl.vault.autofill"', sign_lines[0])
        self.assertTrue(sign_lines[1].endswith("/PlugIns/VaultSafari.appex"), sign_lines)
        self.assertIn('identifier "com.nckrtl.vault.safari"', sign_lines[1])
        self.assertTrue(sign_lines[2].endswith("/Vault.app"), sign_lines)
        self.assertIn('identifier "com.nckrtl.vault"', sign_lines[2])

    def test_vault_enforces_entitlements_keychain_group_designkit_bundle_and_safari_js(self) -> None:
        h, v_cfg, v_state, shared_pin = self.make_vault_harness()
        ctx = self._vault_runtime(h, v_cfg, v_state, shared_pin)

        # 1. VaultKeychainGroup missing TeamID prefix (empty $(AppIdentifierPrefix)) rejected on outer & extensions
        for kwargs in (
            {"outer_kc_group": "com.nckrtl.vault.shared"},
            {"autofill_kc_group": "com.nckrtl.vault.shared"},
            {"safari_kc_group": "com.nckrtl.vault.shared"},
            {"outer_kc_group": None},
            {"safari_kc_group": None},
        ):
            art, ev, sha = self._stage_vault_release(h, **kwargs)  # type: ignore[arg-type]
            rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="vault")
            self.assertEqual(rc, R.EXIT_ERROR, kwargs)
            self.assertEqual(res["error_code"], "info_plist_mismatch", kwargs)

        # 2. Disallowed JS files (evil.js, nested sub/background.js, VaultAutoFill JS, outer JS) rejected
        js_reject_cases = [
            [{"path": "Vault.app/PlugIns/VaultSafari.appex/evil.js", "type": "file", "mode": 0o644, "data": b"alert(1);"}],
            [
                {"path": "Vault.app/PlugIns/VaultSafari.appex/sub", "type": "dir", "mode": 0o755},
                {"path": "Vault.app/PlugIns/VaultSafari.appex/sub/background.js", "type": "file", "mode": 0o644, "data": b"x"},
            ],
            [{"path": "Vault.app/PlugIns/VaultAutoFill.appex/background.js", "type": "file", "mode": 0o644, "data": b"x"}],
            [{"path": "Vault.app/background.js", "type": "file", "mode": 0o644, "data": b"x"}],
        ]
        for extra in js_reject_cases:
            art, ev, sha = self._stage_vault_release(h, extra_members=extra)
            rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="vault")
            self.assertEqual(rc, R.EXIT_ERROR, extra)
            self.assertEqual(res["error_code"], "nested_code_refused", extra)

        # 3. Mach-O or _CodeSignature inside extension DesignKit_DesignKit.bundle rejected
        art, ev, sha = self._stage_vault_release(h, extra_members=[
            {"path": "Vault.app/PlugIns/VaultAutoFill.appex/DesignKit_DesignKit.bundle/smuggled", "type": "file", "mode": 0o644, "data": h.unsigned_macho},
        ])
        rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="vault")
        self.assertEqual(rc, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "nested_code_refused")

        art, ev, sha = self._stage_vault_release(h, extra_members=[
            {"path": "Vault.app/PlugIns/VaultSafari.appex/DesignKit_DesignKit.bundle/_CodeSignature", "type": "dir", "mode": 0o755},
            {"path": "Vault.app/PlugIns/VaultSafari.appex/DesignKit_DesignKit.bundle/_CodeSignature/CodeResources", "type": "file", "mode": 0o644, "data": b"<plist/>"},
        ])
        rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="vault")
        self.assertEqual(rc, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "archive_unsafe")

        # 4. autofill-credential-provider rejected on VaultSafari.appex (xcent & profile) and on Operator
        art, ev, sha = self._stage_vault_release(h)
        self._write_target_material(
            h,
            v_cfg,
            R.VAULT_SAFARI_EXT.bundle_id,
            R.VAULT_SAFARI_EXT.profile_filename,
            R.VAULT_SAFARI_EXT.xcent_filename,
            R.VAULT_SAFARI_EXT.required_app_groups,
            R.VAULT_SAFARI_EXT.effective_keychain_access_groups(),
            False,
            xcent_override={
                "application-identifier": R.VAULT_SAFARI_EXT.app_identifier,
                "com.apple.developer.team-identifier": R.TEAM_ID,
                "keychain-access-groups": ["9SVJ4SYB9B.com.nckrtl.vault.shared"],
                "com.apple.security.application-groups": ["group.com.nckrtl.vault"],
                R.AUTOFILL_CREDENTIAL_PROVIDER_ENTITLEMENT: True,
            },
        )
        rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="vault")
        self.assertEqual(rc, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "entitlements_refused")

        # Restore VaultSafari xcent, reject autofill-credential-provider in VaultSafari profile
        self._write_target_material(
            h,
            v_cfg,
            R.VAULT_SAFARI_EXT.bundle_id,
            R.VAULT_SAFARI_EXT.profile_filename,
            R.VAULT_SAFARI_EXT.xcent_filename,
            R.VAULT_SAFARI_EXT.required_app_groups,
            R.VAULT_SAFARI_EXT.effective_keychain_access_groups(),
            False,
            profile_entitlements_override={
                "application-identifier": R.VAULT_SAFARI_EXT.app_identifier,
                "com.apple.developer.team-identifier": R.TEAM_ID,
                "keychain-access-groups": [f"{R.TEAM_ID}.*"],
                "com.apple.security.application-groups": ["group.com.nckrtl.vault"],
                R.AUTOFILL_CREDENTIAL_PROVIDER_ENTITLEMENT: True,
                "get-task-allow": True,
            },
        )
        rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="vault")
        self.assertEqual(rc, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "profile_entitlements_refused")

        # Restore VaultSafari with explicit non-wildcard keychain-access-groups grant in profile,
        # and verify wrong keychain-access-groups in outer Vault-Release.xcent is rejected.
        self._write_target_material(
            h,
            v_cfg,
            R.VAULT_SAFARI_EXT.bundle_id,
            R.VAULT_SAFARI_EXT.profile_filename,
            R.VAULT_SAFARI_EXT.xcent_filename,
            R.VAULT_SAFARI_EXT.required_app_groups,
            R.VAULT_SAFARI_EXT.effective_keychain_access_groups(),
            False,
            profile_entitlements_override={
                "application-identifier": R.VAULT_SAFARI_EXT.app_identifier,
                "com.apple.developer.team-identifier": R.TEAM_ID,
                "keychain-access-groups": ["9SVJ4SYB9B.com.nckrtl.vault.shared"],
                "com.apple.security.application-groups": ["group.com.nckrtl.vault"],
                "get-task-allow": True,
            },
        )
        self._write_target_material(
            h,
            v_cfg,
            R.VAULT_PROFILE.bundle_id,
            R.VAULT_PROFILE.outer_profile_filename,
            R.VAULT_PROFILE.outer_xcent_filename,
            R.VAULT_PROFILE.required_app_groups,
            R.VAULT_PROFILE.effective_keychain_access_groups(),
            True,
            xcent_override={
                "application-identifier": R.VAULT_PROFILE.app_identifier,
                "com.apple.developer.team-identifier": R.TEAM_ID,
                "keychain-access-groups": [R.VAULT_PROFILE.app_identifier],
                "com.apple.security.application-groups": ["group.com.nckrtl.vault"],
                R.AUTOFILL_CREDENTIAL_PROVIDER_ENTITLEMENT: True,
            },
        )
        rc, res = R.execute_release(artifact_path=art, evidence_path=ev, expected_sha256=sha, ctx=ctx, app_slug="vault")
        self.assertEqual(rc, R.EXIT_ERROR)
        self.assertEqual(res["error_code"], "entitlements_refused")

        # Operator must reject autofill-credential-provider in validate_app_entitlements
        with self.assertRaises(R.ReleaseError) as op_cm:
            R.validate_app_entitlements(
                {
                    "application-identifier": R.OPERATOR_PROFILE.app_identifier,
                    "com.apple.developer.team-identifier": R.TEAM_ID,
                    "keychain-access-groups": [R.OPERATOR_PROFILE.app_identifier],
                    "com.apple.security.application-groups": ["group.com.nckrtl.operator"],
                    R.AUTOFILL_CREDENTIAL_PROVIDER_ENTITLEMENT: True,
                },
                source="Operator-Release.xcent",
                target_bundle_id=R.OPERATOR_PROFILE.bundle_id,
                required_app_groups=R.OPERATOR_PROFILE.required_app_groups,
                allow_false_get_task_allow=False,
            )
        self.assertEqual(op_cm.exception.code, "entitlements_refused")


if __name__ == "__main__":
    unittest.main()
