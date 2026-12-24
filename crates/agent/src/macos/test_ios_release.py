#!/usr/bin/env python3
"""Unit tests for the generic Orbit iOS delivery script (`ios_release.py`)."""

from __future__ import annotations

from datetime import datetime, timedelta, timezone
import hashlib
import io
import json
import os
from pathlib import Path
import plistlib
import stat
import struct
import sys
import tempfile
import unittest
import zipfile

SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

import ios_release  # noqa: E402

TEAM_ID = "TEAM123456"
DEVICE_UDID = "00008110-001234567890001E"
COREDEVICE_ID = "11111111-2222-3333-4444-555555555555"
SAMPLE_COMMIT = "0123456789abcdef0123456789abcdef01234567"


def _der_len(n: int) -> bytes:
    if n < 0x80:
        return bytes([n])
    encoded = n.to_bytes((n.bit_length() + 7) // 8, "big")
    return bytes([0x80 | len(encoded)]) + encoded


def _der_tlv(tag: int, body: bytes) -> bytes:
    return bytes([tag]) + _der_len(len(body)) + body


def make_test_x509_der(cn: str, ou: str, not_before: datetime, not_after: datetime) -> bytes:
    nb = _der_tlv(0x18, not_before.strftime("%Y%m%d%H%M%SZ").encode("ascii"))
    na = _der_tlv(0x18, not_after.strftime("%Y%m%d%H%M%SZ").encode("ascii"))
    validity = _der_tlv(0x30, nb + na)
    oid_cn = _der_tlv(0x06, bytes([0x55, 0x04, 0x03]))
    oid_ou = _der_tlv(0x06, bytes([0x55, 0x04, 0x0B]))
    rdn_cn = _der_tlv(0x31, _der_tlv(0x30, oid_cn + _der_tlv(0x0C, cn.encode("utf-8"))))
    rdn_ou = _der_tlv(0x31, _der_tlv(0x30, oid_ou + _der_tlv(0x0C, ou.encode("utf-8"))))
    subject = _der_tlv(0x30, rdn_cn + rdn_ou)
    tbs = (
        _der_tlv(0xA0, _der_tlv(0x02, b"\x02"))
        + _der_tlv(0x02, b"\x01")
        + _der_tlv(0x30, b"")
        + _der_tlv(0x30, b"")
        + validity
        + subject
    )
    return _der_tlv(0x30, _der_tlv(0x30, tbs))


def build_arm64_ios_macho(*, filetype: int = ios_release.MH_EXECUTE, platform: int = ios_release.PLATFORM_IOS) -> bytes:
    # Minimal thin arm64 iOS Mach-O with __LINKEDIT ending at EOF + LC_BUILD_VERSION
    header_size = 32
    linkedit_cmd_size = 72
    build_ver_cmd_size = 24
    sizeofcmds = linkedit_cmd_size + build_ver_cmd_size
    total_size = 0x4000  # 16 KiB exact page
    linkedit_off = header_size + sizeofcmds
    linkedit_size = total_size - linkedit_off

    buf = bytearray(total_size)
    struct.pack_into(
        "<IIIIIIII",
        buf,
        0,
        ios_release.MH_MAGIC_64,
        ios_release.CPU_TYPE_ARM64,
        ios_release.CPU_SUBTYPE_ARM64_ALL,
        filetype,
        2,
        sizeofcmds,
        0,
        0,
    )
    # LC_SEGMENT_64 __LINKEDIT
    off = 32
    struct.pack_into("<II", buf, off, ios_release.LC_SEGMENT_64, linkedit_cmd_size)
    buf[off + 8 : off + 18] = b"__LINKEDIT"
    struct.pack_into(
        "<QQQQIIII",
        buf,
        off + 24,
        0x100004000,
        ios_release._round_up_arm64_page(linkedit_size),
        linkedit_off,
        linkedit_size,
        1,
        1,
        0,
        0,
    )
    # LC_BUILD_VERSION
    off += linkedit_cmd_size
    struct.pack_into("<IIIIII", buf, off, ios_release.LC_BUILD_VERSION, build_ver_cmd_size, platform, 0, 0, 0)
    return bytes(buf)


def make_spec_dict(*, with_extensions: bool = True) -> dict:
    exts = []
    if with_extensions:
        exts = [
            {
                "bundle_name": "AcmeAutoFill.appex",
                "bundle_id": "com.example.acme.ios.autofill",
                "executable_name": "AcmeAutoFill",
                "extension_point": "com.apple.authentication-services-credential-provider-ui",
                "profile_path": "acme-autofill.mobileprovision",
                "xcent_path": "acme-autofill.xcent",
                "required_app_groups": ["group.com.example.acme.shared"],
                "required_keychain_access_groups": [f"{TEAM_ID}.com.example.acme.shared"],
                "requires_autofill_credential_provider": True,
                "allowed_resource_bundles": [],
                "allowed_safari_js": [],
            },
            {
                "bundle_name": "AcmeSafari.appex",
                "bundle_id": "com.example.acme.ios.safari",
                "executable_name": "AcmeSafari",
                "extension_point": "com.apple.Safari.web-extension",
                "profile_path": "acme-safari.mobileprovision",
                "xcent_path": "acme-safari.xcent",
                "required_app_groups": ["group.com.example.acme.shared"],
                "required_keychain_access_groups": [],
                "requires_autofill_credential_provider": False,
                "allowed_resource_bundles": ["WebAssets.bundle"],
                "allowed_safari_js": ["background.js", "content.js"],
            },
        ]
    return {
        "schema": 1,
        "identity": {
            "team_id": TEAM_ID,
            "certificate_class": "Apple Development",
            "config_dir": "acme-ios-signing",
        },
        "device": {
            "alias": "primary-phone",
            "name": "Acme Test Phone",
            "udid": DEVICE_UDID,
            "coredevice_id": COREDEVICE_ID,
        },
        "app": {
            "id": "acme-ios",
            "allowed_repositories": ["acme/mobile-app"],
            "bundle_name": "Acme.app",
            "bundle_id": "com.example.acme.ios",
            "executable_name": "Acme",
            "commit_plist_key": "OrbitAppCommit",
            "baseline_build_number": 100,
            "profile_path": "acme.mobileprovision",
            "xcent_path": "acme-release.xcent",
            "required_app_groups": ["group.com.example.acme.shared"],
            "required_keychain_access_groups": [f"{TEAM_ID}.com.example.acme.shared"],
            "requires_autofill_credential_provider": False,
            "extra_required_plist_values": {"CFBundleDisplayName": "Acme"},
            "extensions": exts,
        },
    }


def write_exec_script(path: Path, body: str) -> None:
    path.write_text(f"#!{sys.executable}\n{body}\n", encoding="utf-8")
    os.chmod(path, 0o700)


class GenericIosReleaseTests(unittest.TestCase):
    def test_no_hardcoded_vendor_bundle_ids_or_team_ids_in_script(self) -> None:
        import re

        source = (SCRIPT_DIR / "ios_release.py").read_text(encoding="utf-8")
        # Ensure no non-Apple reverse-DNS bundle identifiers are hardcoded in ios_release.py.
        non_apple_ids = [
            m.group(0)
            for m in re.finditer(r'"com\.[a-z0-9_-]+\.[a-z0-9_.-]+"', source)
            if not m.group(0).startswith('"com.apple.')
        ]
        self.assertEqual(non_apple_ids, [], f"unexpected hardcoded bundle IDs: {non_apple_ids}")
        # Ensure no concrete 10-char Apple Team ID strings are hardcoded.
        team_literals = re.findall(r'"[A-Z0-9]{10}"', source)
        self.assertEqual(team_literals, [], f"unexpected hardcoded team IDs: {team_literals}")

    def test_spec_json_loading_and_validation(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            os.chmod(root, 0o700)
            spec_path = root / "app-spec.json"
            spec_dict = make_spec_dict(with_extensions=True)
            spec_path.write_text(json.dumps(spec_dict), encoding="utf-8")
            os.chmod(spec_path, 0o600)

            redactor = ios_release.Redactor()
            spec = ios_release.load_spec_file(spec_path, redactor)
            self.assertEqual(spec.team_id, TEAM_ID)
            self.assertEqual(spec.app.target_id, "acme-ios")
            self.assertEqual(len(spec.app.extensions), 2)
            # Sensitive IDs are registered with redactor
            self.assertNotIn(DEVICE_UDID, redactor.scrub(f"udid={DEVICE_UDID}"))
            self.assertNotIn(COREDEVICE_ID, redactor.scrub(f"id={COREDEVICE_ID}"))

            # Reject allowed_safari_js on non-Safari extension point
            bad_spec = make_spec_dict(with_extensions=True)
            bad_spec["app"]["extensions"][0]["allowed_safari_js"] = ["evil.js"]
            with self.assertRaises(ios_release.ReleaseError) as ctx:
                ios_release.parse_delivery_spec(bad_spec, ios_release.Redactor())
            self.assertEqual(ctx.exception.code, "spec_invalid")

    def test_rejects_get_task_allow_true_and_bare_wildcards(self) -> None:
        base_ent = {
            "application-identifier": f"{TEAM_ID}.com.example.acme.ios",
            "com.apple.developer.team-identifier": TEAM_ID,
            "com.apple.security.application-groups": ["group.com.example.acme.shared"],
            "keychain-access-groups": [f"{TEAM_ID}.com.example.acme.shared"],
        }
        # Valid without get-task-allow or with get-task-allow=False
        ios_release.validate_target_entitlements(
            dict(base_ent),
            team_id=TEAM_ID,
            bundle_id="com.example.acme.ios",
            required_app_groups=("group.com.example.acme.shared",),
            required_keychain_access_groups=(f"{TEAM_ID}.com.example.acme.shared",),
            requires_autofill_credential_provider=False,
            source="test.xcent",
        )
        ios_release.validate_target_entitlements(
            {**base_ent, "get-task-allow": False},
            team_id=TEAM_ID,
            bundle_id="com.example.acme.ios",
            required_app_groups=("group.com.example.acme.shared",),
            required_keychain_access_groups=(f"{TEAM_ID}.com.example.acme.shared",),
            requires_autofill_credential_provider=False,
            source="test.xcent",
        )

        # Unconditionally refuse get-task-allow=True
        with self.assertRaises(ios_release.ReleaseError) as ctx:
            ios_release.validate_target_entitlements(
                {**base_ent, "get-task-allow": True},
                team_id=TEAM_ID,
                bundle_id="com.example.acme.ios",
                required_app_groups=("group.com.example.acme.shared",),
                required_keychain_access_groups=(f"{TEAM_ID}.com.example.acme.shared",),
                requires_autofill_credential_provider=False,
                source="test.xcent",
            )
        self.assertEqual(ctx.exception.code, "entitlements_refused")

        # Refuse bare "*" wildcards in keychain-access-groups, app-groups, or application-identifier
        for bad_override in (
            {"keychain-access-groups": ["*"]},
            {"keychain-access-groups": [f"{TEAM_ID}.*"]},
            {"com.apple.security.application-groups": ["*"]},
            {"application-identifier": "*"},
        ):
            with self.assertRaises(ios_release.ReleaseError) as ctx:
                ios_release.validate_target_entitlements(
                    {**base_ent, **bad_override},
                    team_id=TEAM_ID,
                    bundle_id="com.example.acme.ios",
                    required_app_groups=("group.com.example.acme.shared",),
                    required_keychain_access_groups=(f"{TEAM_ID}.com.example.acme.shared",),
                    requires_autofill_credential_provider=False,
                    source="test.xcent",
                )
            self.assertEqual(ctx.exception.code, "entitlements_refused")

    def test_inside_out_appex_then_app_signing_order_and_install(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()
            os.chmod(root, 0o700)
            home = root / "home"
            config_dir = home / ".config" / "acme-ios-signing"
            state_dir = home / ".local" / "state" / "acme-ios-signing" / "acme-ios" / "primary-phone"
            keychain = home / "Library" / "Keychains" / "login.keychain-db"
            bins = root / "bin"
            tmp_parent = root / "tmp"
            for d in (home, config_dir, keychain.parent, bins, tmp_parent):
                d.mkdir(parents=True, exist_ok=True)
                os.chmod(d, 0o700)
            keychain.write_bytes(b"fake-keychain")
            os.chmod(keychain, 0o600)

            now = datetime(2026, 6, 1, 12, 0, 0, tzinfo=timezone.utc)
            cert_cn = f"Apple Development: Acme Builder ({TEAM_ID})"
            cert_der = make_test_x509_der(cert_cn, TEAM_ID, now - timedelta(days=30), now + timedelta(days=300))
            cert_sha1 = hashlib.sha1(cert_der).hexdigest().upper()

            def write_profile_and_xcent(
                prof_name: str,
                xcent_name: str,
                bundle_id: str,
                app_groups: list[str],
                kags: list[str],
                autofill: bool,
            ) -> None:
                xcent: dict = {
                    "application-identifier": f"{TEAM_ID}.{bundle_id}",
                    "com.apple.developer.team-identifier": TEAM_ID,
                }
                if app_groups:
                    xcent["com.apple.security.application-groups"] = app_groups
                if kags:
                    xcent["keychain-access-groups"] = kags
                if autofill:
                    xcent[ios_release.AUTOFILL_ENTITLEMENT_KEY] = True
                xp = config_dir / xcent_name
                xp.write_bytes(plistlib.dumps(xcent))
                os.chmod(xp, 0o600)

                prof_ent = dict(xcent)
                if "keychain-access-groups" not in prof_ent:
                    prof_ent["keychain-access-groups"] = [f"{TEAM_ID}.*"]
                prof_plist = {
                    "UUID": "22222222-3333-4444-5555-666666666666",
                    "Name": f"Profile {bundle_id}",
                    "TeamIdentifier": [TEAM_ID],
                    "ApplicationIdentifierPrefix": [TEAM_ID],
                    "Platform": ["iOS"],
                    "CreationDate": now - timedelta(days=1),
                    "ExpirationDate": now + timedelta(days=200),
                    "ProvisionedDevices": [DEVICE_UDID],
                    "Entitlements": prof_ent,
                    "DeveloperCertificates": [cert_der],
                }
                pp = config_dir / prof_name
                pp.write_bytes(plistlib.dumps(prof_plist))
                os.chmod(pp, 0o600)

            write_profile_and_xcent(
                "acme.mobileprovision",
                "acme-release.xcent",
                "com.example.acme.ios",
                ["group.com.example.acme.shared"],
                [f"{TEAM_ID}.com.example.acme.shared"],
                False,
            )
            write_profile_and_xcent(
                "acme-autofill.mobileprovision",
                "acme-autofill.xcent",
                "com.example.acme.ios.autofill",
                ["group.com.example.acme.shared"],
                [f"{TEAM_ID}.com.example.acme.shared"],
                True,
            )
            write_profile_and_xcent(
                "acme-safari.mobileprovision",
                "acme-safari.xcent",
                "com.example.acme.ios.safari",
                ["group.com.example.acme.shared"],
                [],
                False,
            )

            # Build unsigned ZIP with 2 extensions + evidence.json
            macho = build_arm64_ios_macho()
            outer_plist = plistlib.dumps({
                "CFBundleIdentifier": "com.example.acme.ios",
                "CFBundleExecutable": "Acme",
                "CFBundlePackageType": "APPL",
                "CFBundleDisplayName": "Acme",
                "CFBundleShortVersionString": "2.1.0",
                "CFBundleVersion": "106",
                "OrbitAppCommit": SAMPLE_COMMIT,
                "CFBundleSupportedPlatforms": ["iPhoneOS"],
            })
            af_plist = plistlib.dumps({
                "CFBundleIdentifier": "com.example.acme.ios.autofill",
                "CFBundleExecutable": "AcmeAutoFill",
                "CFBundlePackageType": "XPC!",
                "CFBundleVersion": "106",
                "NSExtension": {"NSExtensionPointIdentifier": "com.apple.authentication-services-credential-provider-ui"},
            })
            sf_plist = plistlib.dumps({
                "CFBundleIdentifier": "com.example.acme.ios.safari",
                "CFBundleExecutable": "AcmeSafari",
                "CFBundlePackageType": "XPC!",
                "CFBundleVersion": "106",
                "NSExtension": {"NSExtensionPointIdentifier": "com.apple.Safari.web-extension"},
            })

            file_entries = [
                ("Acme.app/Info.plist", outer_plist, 0o644),
                ("Acme.app/Acme", macho, 0o755),
                ("Acme.app/PlugIns/AcmeAutoFill.appex/Info.plist", af_plist, 0o644),
                ("Acme.app/PlugIns/AcmeAutoFill.appex/AcmeAutoFill", macho, 0o755),
                ("Acme.app/PlugIns/AcmeSafari.appex/Info.plist", sf_plist, 0o644),
                ("Acme.app/PlugIns/AcmeSafari.appex/AcmeSafari", macho, 0o755),
                ("Acme.app/PlugIns/AcmeSafari.appex/background.js", b"console.log(1);", 0o644),
                ("Acme.app/PlugIns/AcmeSafari.appex/WebAssets.bundle/icon.png", b"PNG", 0o644),
            ]
            dirs = [
                "Acme.app/",
                "Acme.app/PlugIns/",
                "Acme.app/PlugIns/AcmeAutoFill.appex/",
                "Acme.app/PlugIns/AcmeSafari.appex/",
                "Acme.app/PlugIns/AcmeSafari.appex/WebAssets.bundle/",
            ]
            zbuf = io.BytesIO()
            with zipfile.ZipFile(zbuf, "w", compression=zipfile.ZIP_STORED) as zf:
                for d in dirs:
                    zi = zipfile.ZipInfo(d)
                    zi.create_system = 3
                    zi.external_attr = (stat.S_IFDIR | 0o755) << 16
                    zf.writestr(zi, b"")
                for fpath, fdata, fmode in file_entries:
                    zi = zipfile.ZipInfo(fpath)
                    zi.create_system = 3
                    zi.external_attr = (stat.S_IFREG | fmode) << 16
                    zf.writestr(zi, fdata)
            zip_bytes = zbuf.getvalue()
            zip_sha = hashlib.sha256(zip_bytes).hexdigest()

            artifact_path = root / "unsigned.zip"
            artifact_path.write_bytes(zip_bytes)
            os.chmod(artifact_path, 0o600)

            evidence_doc = {
                "schema": ios_release.SCHEMA_EVIDENCE,
                "target_id": "acme-ios",
                "device_alias": "primary-phone",
                "release_id": f"acme-ios-{SAMPLE_COMMIT}",
                "created_at": now.strftime("%Y-%m-%dT%H:%M:%SZ"),
                "source": {
                    "repository": "acme/mobile-app",
                    "commit": SAMPLE_COMMIT,
                    "ci_artifact_id": 123,
                    "ci_unsigned_sha256": zip_sha,
                    "build_host": "ci-run-99-attempt-1",
                },
                "checks": {
                    "ci_verified": True,
                    "ci_run_id": 99,
                    "ci_run_attempt": 1,
                    "ci_head_sha": SAMPLE_COMMIT,
                },
                "artifact": {
                    "filename": "acme-ios-2.1.0-106-unsigned.zip",
                    "bundle_name": "Acme.app",
                    "bundle_id": "com.example.acme.ios",
                    "marketing_version": "2.1.0",
                    "build_number": "106",
                    "sha256": zip_sha,
                    "size_bytes": len(zip_bytes),
                    "signed": False,
                    "files": [
                        {
                            "path": p,
                            "sha256": hashlib.sha256(b).hexdigest(),
                            "size_bytes": len(b),
                            "mode": f"{m:04o}",
                        }
                        for p, b, m in file_entries
                    ],
                },
            }
            ev_bytes = json.dumps(evidence_doc).encode("utf-8")
            ev_sha = hashlib.sha256(ev_bytes).hexdigest()
            evidence_path = root / "evidence.json"
            evidence_path.write_bytes(ev_bytes)
            os.chmod(evidence_path, 0o600)

            sign_log = root / "codesign.log"
            install_flag = root / "installed.flag"

            # Mock Apple tools
            write_exec_script(bins / "sysctl", "print('0')")
            write_exec_script(bins / "scutil", "print('delivery-mac')")
            write_exec_script(bins / "hostname", "print('delivery-mac')")
            write_exec_script(
                bins / "security",
                f"""
import sys
from pathlib import Path
args = sys.argv[1:]
if args[0] == 'cms':
    i = args.index('-i')
    sys.stdout.buffer.write(Path(args[i + 1]).read_bytes())
elif args[0] == 'find-identity':
    print('  1) {cert_sha1} "{cert_cn}"')
else:
    sys.exit(1)
""",
            )
            write_exec_script(
                bins / "ditto",
                """
import os, shutil, stat, sys, zipfile
from pathlib import Path
args = sys.argv[1:]
if '-x' in args:
    src, dst = Path(args[-2]), Path(args[-1])
    with zipfile.ZipFile(src, 'r') as zf:
        for info in zf.infolist():
            out = dst / info.filename
            if info.is_dir():
                out.mkdir(parents=True, exist_ok=True)
            else:
                out.parent.mkdir(parents=True, exist_ok=True)
                out.write_bytes(zf.read(info.filename))
                os.chmod(out, (info.external_attr >> 16) & 0o777)
elif '-c' in args:
    src, dst = Path(args[-2]), Path(args[-1])
    with zipfile.ZipFile(dst, 'w', compression=zipfile.ZIP_STORED) as zf:
        for cur, dirs, files in os.walk(src):
            dirs.sort(); files.sort()
            rel_dir = Path(cur).relative_to(src.parent).as_posix() + '/'
            zi = zipfile.ZipInfo(rel_dir)
            zi.create_system = 3
            zi.external_attr = (stat.S_IFDIR | 0o755) << 16
            zf.writestr(zi, b'')
            for f in files:
                p = Path(cur) / f
                rel = p.relative_to(src.parent).as_posix()
                mode = os.lstat(p).st_mode & 0o777
                zi = zipfile.ZipInfo(rel)
                zi.create_system = 3
                zi.external_attr = (stat.S_IFREG | mode) << 16
                zf.writestr(zi, p.read_bytes())
else:
    src, dst = Path(args[-2]), Path(args[-1])
    shutil.copytree(src, dst)
""",
            )
            write_exec_script(
                bins / "codesign",
                f"""
import os, plistlib, sys
from pathlib import Path
args = sys.argv[1:]
log = Path({str(sign_log)!r})
if '--force' in args and '--sign' in args:
    target = Path(args[-1])
    xcent = Path(args[args.index('--entitlements') + 1])
    with log.open('a', encoding='utf-8') as f:
        f.write(f'SIGN:{{target.name}}\\n')
    cs_dir = target / '_CodeSignature'
    cs_dir.mkdir(exist_ok=True)
    # Store xcent inside CodeResources in mock so -d --entitlements can return it cleanly
    (cs_dir / 'CodeResources').write_bytes(xcent.read_bytes())
    os.chmod(cs_dir / 'CodeResources', 0o644)
elif '--verify' in args:
    target = Path(args[-1])
    with log.open('a', encoding='utf-8') as f:
        f.write(f'VERIFY:{{target.name}}\\n')
elif '-dvv' in args:
    target = Path(args[-1])
    info = plistlib.loads((target / 'Info.plist').read_bytes())
    bid = info['CFBundleIdentifier']
    sys.stderr.write(f'Identifier={{bid}}\\nTeamIdentifier={TEAM_ID}\\n')
    sys.stderr.write('Authority={cert_cn}\\n')
    sys.stderr.write('Authority=Apple Worldwide Developer Relations Certification Authority\\n')
    sys.stderr.write('Authority=Apple Root CA\\n')
elif '-d' in args and '--entitlements' in args:
    target = Path(args[-1])
    sys.stdout.buffer.write((target / '_CodeSignature' / 'CodeResources').read_bytes())
elif '--remove-signature' in args:
    pass
else:
    sys.exit(1)
""",
            )
            write_exec_script(
                bins / "xcrun",
                f"""
import json, sys
from pathlib import Path
args = sys.argv[1:]
out = Path(args[args.index('--json-output') + 1])
flag = Path({str(install_flag)!r})
if args[1:3] == ['list', 'devices']:
    payload = {{
        'info': {{'outcome': 'success'}},
        'result': {{
            'devices': [{{
                'identifier': {COREDEVICE_ID!r},
                'properties': {{
                    'hardware': {{'udid': {DEVICE_UDID!r}, 'fidelity': 'physical', 'osPlatform': 'iOS', 'productFamily': 'iPhone'}},
                    'state': {{'name': 'Acme Test Phone', 'bootState': 'booted', 'developerModeStatus': {{'enabled': {{'mode': 1}}}}}},
                    'connection': {{'pairingState': 'paired', 'state': 'connected'}},
                }},
            }}],
        }},
    }}
elif args[1:4] == ['device', 'info', 'apps']:
    apps = []
    if flag.exists():
        apps.append({{'bundleIdentifier': 'com.example.acme.ios', 'builtByDeveloper': True, 'version': '2.1.0', 'bundleVersion': '106'}})
    payload = {{
        'info': {{'outcome': 'success'}},
        'result': {{
            'deviceIdentifier': {COREDEVICE_ID!r},
            'matchingBundleIdentifier': 'com.example.acme.ios',
            'apps': apps,
        }},
    }}
elif args[1:4] == ['device', 'install', 'app']:
    flag.write_text('installed', encoding='utf-8')
    payload = {{'info': {{'outcome': 'success'}}, 'result': {{}}}}
else:
    sys.exit(1)
out.write_text(json.dumps(payload), encoding='utf-8')
""",
            )

            spec = ios_release.parse_delivery_spec(make_spec_dict(with_extensions=True), ios_release.Redactor())
            ctx = ios_release.RuntimeConfig(
                platform="darwin",
                uid=os.getuid(),
                home=home,
                config_dir=config_dir,
                state_dir=state_dir,
                login_keychain=keychain,
                temp_parent=tmp_parent,
                codesign_bin=bins / "codesign",
                security_bin=bins / "security",
                ditto_bin=bins / "ditto",
                xcrun_bin=bins / "xcrun",
                scutil_bin=bins / "scutil",
                sysctl_bin=bins / "sysctl",
                hostname_bin=bins / "hostname",
                spec=spec,
                now_utc=now,
            )

            exit_code, result = ios_release.execute_release(
                artifact_path=artifact_path,
                evidence_path=evidence_path,
                expected_sha256=zip_sha,
                expected_evidence_sha256=ev_sha,
                ctx=ctx,
            )
            self.assertEqual(exit_code, ios_release.EXIT_OK, f"release failed: {result}")
            self.assertEqual(result["status"], "installed")
            self.assertEqual(result["app_launched"], False)
            self.assertEqual(result["target_id"], "acme-ios")
            self.assertEqual(result["device_alias"], "primary-phone")
            self.assertEqual(result["build_number"], "106")

            # Verify inside-out signing order: .appex extensions MUST be signed before outer .app!
            log_lines = sign_log.read_text(encoding="utf-8").splitlines()
            sign_order = [line.split(":", 1)[1] for line in log_lines if line.startswith("SIGN:")]
            self.assertEqual(sign_order, ["AcmeAutoFill.appex", "AcmeSafari.appex", "Acme.app"])

            verify_order = [line.split(":", 1)[1] for line in log_lines if line.startswith("VERIFY:")]
            self.assertEqual(verify_order, ["AcmeAutoFill.appex", "AcmeSafari.appex", "Acme.app"])

            # Verify zero sensitive tokens leaked in JSON receipt
            dumped = json.dumps(result)
            self.assertNotIn(DEVICE_UDID, dumped)
            self.assertNotIn(COREDEVICE_ID, dumped)
            self.assertNotIn(cert_cn, dumped)

    def test_rejects_nested_code_signature_in_app_and_appex(self) -> None:
        spec = ios_release.parse_delivery_spec(make_spec_dict(with_extensions=True), ios_release.Redactor())
        ext_by_name = {ext.bundle_name: ext for ext in spec.app.extensions}

        # Top-level _CodeSignature/CodeResources allowed only when allow_signed_artifacts=True.
        ios_release._validate_bundle_member_policy(
            "Acme.app/_CodeSignature/CodeResources",
            "file",
            0o644,
            b"<plist/>",
            app=spec.app,
            ext_by_name=ext_by_name,
            allow_signed_artifacts=True,
        )
        ios_release._validate_bundle_member_policy(
            "Acme.app/PlugIns/AcmeSafari.appex/_CodeSignature/CodeResources",
            "file",
            0o644,
            b"<plist/>",
            app=spec.app,
            ext_by_name=ext_by_name,
            allow_signed_artifacts=True,
        )

        # Nested _CodeSignature (and case variants) MUST be rejected at depth >= 2 regardless of allow_signed_artifacts.
        bad_paths = [
            "Acme.app/Resources/_CodeSignature/CodeResources",
            "Acme.app/Resources/_codesignature/CodeResources",
            "Acme.app/_codesignature/CodeResources",
            "Acme.app/PlugIns/AcmeSafari.appex/Sub/_CodeSignature/CodeResources",
            "Acme.app/PlugIns/AcmeSafari.appex/WebAssets.bundle/_CodeSignature/CodeResources",
            "Acme.app/PlugIns/AcmeSafari.appex/_codesignature/CodeResources",
        ]
        for allow_signed in (False, True):
            for bad_path in bad_paths:
                with self.assertRaises(ios_release.ReleaseError, msg=f"{bad_path} allow_signed={allow_signed}") as ctx:
                    ios_release._validate_bundle_member_policy(
                        bad_path,
                        "file",
                        0o644,
                        b"<plist/>",
                        app=spec.app,
                        ext_by_name=ext_by_name,
                        allow_signed_artifacts=allow_signed,
                    )
                self.assertEqual(ctx.exception.code, "archive_unsafe")

    def test_safe_loads_plist_rejects_duplicate_keys_entity_and_misplaced_key(self) -> None:
        spec = ios_release.parse_delivery_spec(make_spec_dict(with_extensions=True), ios_release.Redactor())

        # Duplicate top-level key in .xcent (last-key-wins bypass attempt)
        dup_xcent = (
            b'<?xml version="1.0" encoding="UTF-8"?>\n'
            b'<plist version="1.0"><dict>\n'
            b'  <key>get-task-allow</key><true/>\n'
            b'  <key>get-task-allow</key><false/>\n'
            b'</dict></plist>'
        )
        with self.assertRaises(ios_release.ReleaseError) as ctx:
            ios_release.safe_loads_plist(dup_xcent, err_code="entitlements_invalid", label="acme.xcent")
        self.assertEqual(ctx.exception.code, "entitlements_invalid")

        # Duplicate key in outer Info.plist
        dup_info = (
            b'<?xml version="1.0" encoding="UTF-8"?>\n'
            b'<plist version="1.0"><dict>\n'
            b'  <key>CFBundleIdentifier</key><string>com.example.evil</string>\n'
            b'  <key>CFBundleIdentifier</key><string>com.example.acme.ios</string>\n'
            b'  <key>CFBundleExecutable</key><string>Acme</string>\n'
            b'  <key>CFBundlePackageType</key><string>APPL</string>\n'
            b'  <key>CFBundleShortVersionString</key><string>2.1.0</string>\n'
            b'  <key>CFBundleVersion</key><string>106</string>\n'
            b'  <key>OrbitAppCommit</key><string>' + SAMPLE_COMMIT.encode("ascii") + b'</string>\n'
            b'</dict></plist>'
        )
        with self.assertRaises(ios_release.ReleaseError) as ctx:
            ios_release.validate_outer_info_plist(dup_info, spec.app, "2.1.0", "106", SAMPLE_COMMIT)
        self.assertEqual(ctx.exception.code, "info_plist_invalid")

        # Duplicate key in nested <dict> (e.g. inside extension NSExtension)
        dup_nested = (
            b'<?xml version="1.0" encoding="UTF-8"?>\n'
            b'<plist version="1.0"><dict>\n'
            b'  <key>CFBundleIdentifier</key><string>com.example.acme.ios.autofill</string>\n'
            b'  <key>CFBundleExecutable</key><string>AcmeAutoFill</string>\n'
            b'  <key>CFBundlePackageType</key><string>XPC!</string>\n'
            b'  <key>CFBundleVersion</key><string>106</string>\n'
            b'  <key>NSExtension</key><dict>\n'
            b'    <key>NSExtensionPointIdentifier</key><string>com.apple.evil</string>\n'
            b'    <key>NSExtensionPointIdentifier</key><string>com.apple.authentication-services-credential-provider-ui</string>\n'
            b'  </dict>\n'
            b'</dict></plist>'
        )
        with self.assertRaises(ios_release.ReleaseError) as ctx:
            ios_release.validate_extension_info_plist(dup_nested, spec.app.extensions[0], "106")
        self.assertEqual(ctx.exception.code, "info_plist_invalid")

        # <!ENTITY declaration refused
        entity_xml = (
            b'<?xml version="1.0" encoding="UTF-8"?>\n'
            b'<!DOCTYPE plist [<!ENTITY xxe "boom">]>\n'
            b'<plist version="1.0"><dict><key>a</key><string>&xxe;</string></dict></plist>'
        )
        with self.assertRaises(ios_release.ReleaseError) as ctx:
            ios_release.safe_loads_plist(entity_xml, err_code="info_plist_invalid", label="Info.plist")
        self.assertEqual(ctx.exception.code, "info_plist_invalid")

        # <key> outside <dict> refused
        key_in_array = (
            b'<?xml version="1.0" encoding="UTF-8"?>\n'
            b'<plist version="1.0"><dict>\n'
            b'  <key>arr</key><array><key>bad</key><string>x</string></array>\n'
            b'</dict></plist>'
        )
        with self.assertRaises(ios_release.ReleaseError) as ctx:
            ios_release.safe_loads_plist(key_in_array, err_code="info_plist_invalid", label="Info.plist")
        self.assertEqual(ctx.exception.code, "info_plist_invalid")

    def test_refuses_hardlinked_files_in_read_and_copy(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()
            os.chmod(root, 0o700)
            src = root / "secret.xcent"
            src.write_bytes(b"hello")
            os.chmod(src, 0o600)
            link = root / "hardlink.xcent"
            os.link(src, link)

            with self.assertRaises(ios_release.ReleaseError) as ctx:
                ios_release.read_safe_file(
                    src,
                    os.getuid(),
                    allowed_root_symlinks=frozenset({("/var", "private/var"), ("/tmp", "private/tmp")}),
                    max_bytes=1024,
                    strict_private_mode=True,
                    label="secret.xcent",
                )
            self.assertEqual(ctx.exception.code, "unsafe_file")

            spec = ios_release.parse_delivery_spec(make_spec_dict(with_extensions=False), ios_release.Redactor())
            cfg = ios_release.RuntimeConfig(
                platform="darwin",
                uid=os.getuid(),
                home=root,
                config_dir=root,
                state_dir=root,
                login_keychain=root / "login.keychain-db",
                temp_parent=root,
                codesign_bin=Path("/usr/bin/codesign"),
                security_bin=Path("/usr/bin/security"),
                ditto_bin=Path("/usr/bin/ditto"),
                xcrun_bin=Path("/usr/bin/xcrun"),
                scutil_bin=Path("/usr/sbin/scutil"),
                sysctl_bin=Path("/usr/sbin/sysctl"),
                hostname_bin=Path("/bin/hostname"),
                spec=spec,
            )
            with self.assertRaises(ios_release.ReleaseError) as ctx:
                ios_release.copy_staged_file_with_sha256(
                    src,
                    root / "dst.zip",
                    cfg,
                    max_bytes=1024,
                    label="unsigned.zip",
                )
            self.assertEqual(ctx.exception.code, "unsafe_file")

    def test_scoped_prefix_wildcard_profile_for_entitlement_free_targets(self) -> None:
        expected_bundle_id = "com.example.acme.widget"
        expected_app_id = f"{TEAM_ID}.{expected_bundle_id}"

        # Direct helper checks
        self.assertTrue(
            ios_release._profile_app_id_covers(
                f"{TEAM_ID}.com.example.*", expected_app_id, TEAM_ID, True
            )
        )
        self.assertFalse(
            ios_release._profile_app_id_covers(
                f"{TEAM_ID}.com.example.*", expected_app_id, TEAM_ID, False
            )
        )
        for bad_pattern in (
            f"{TEAM_ID}.*",
            "*",
            "OTHER12345.com.example.*",
            f"{TEAM_ID}..*",
            f"{TEAM_ID}.com..*",
            f"{TEAM_ID}.com.*.acme.*",
            f"{TEAM_ID}.com.exampleother.*",
        ):
            self.assertFalse(
                ios_release._profile_app_id_covers(bad_pattern, expected_app_id, TEAM_ID, True),
                msg=f"pattern {bad_pattern!r} must be rejected",
            )

        # End-to-end decode_and_validate_profile checks
        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()
            os.chmod(root, 0o700)
            bins = root / "bin"
            tmpdir = root / "tmp"
            for d in (bins, tmpdir):
                d.mkdir(parents=True, exist_ok=True)
                os.chmod(d, 0o700)

            now = datetime(2026, 6, 1, 12, 0, 0, tzinfo=timezone.utc)
            cert_cn = f"Apple Development: Acme Builder ({TEAM_ID})"
            cert_der = make_test_x509_der(cert_cn, TEAM_ID, now - timedelta(days=30), now + timedelta(days=300))

            write_exec_script(
                bins / "security",
                """
import sys
from pathlib import Path
args = sys.argv[1:]
if args[0] == 'cms':
    i = args.index('-i')
    sys.stdout.buffer.write(Path(args[i + 1]).read_bytes())
else:
    sys.exit(1)
""",
            )
            spec = ios_release.parse_delivery_spec(make_spec_dict(with_extensions=False), ios_release.Redactor())
            cfg = ios_release.RuntimeConfig(
                platform="darwin",
                uid=os.getuid(),
                home=root,
                config_dir=root,
                state_dir=root,
                login_keychain=root / "login.keychain-db",
                temp_parent=tmpdir,
                codesign_bin=Path("/usr/bin/codesign"),
                security_bin=bins / "security",
                ditto_bin=Path("/usr/bin/ditto"),
                xcrun_bin=Path("/usr/bin/xcrun"),
                scutil_bin=Path("/usr/sbin/scutil"),
                sysctl_bin=Path("/usr/sbin/sysctl"),
                hostname_bin=Path("/bin/hostname"),
                spec=spec,
                now_utc=now,
            )
            device_pin = ios_release.DevicePin(
                alias="primary-phone",
                device_name="Acme Test Phone",
                udid=DEVICE_UDID,
                core_device_identifier=COREDEVICE_ID,
            )

            def make_profile_bytes(
                profile_app_id: str,
                *,
                app_groups: list[str] | None = None,
                autofill: bool = False,
            ) -> bytes:
                ent: dict = {
                    "application-identifier": profile_app_id,
                    "com.apple.developer.team-identifier": TEAM_ID,
                    "keychain-access-groups": [f"{TEAM_ID}.*"],
                }
                if app_groups is not None:
                    ent["com.apple.security.application-groups"] = app_groups
                if autofill:
                    ent[ios_release.AUTOFILL_ENTITLEMENT_KEY] = True
                return plistlib.dumps(
                    {
                        "UUID": "33333333-4444-5555-6666-777777777777",
                        "Name": "Acme Wildcard Profile",
                        "TeamIdentifier": [TEAM_ID],
                        "ApplicationIdentifierPrefix": [TEAM_ID],
                        "Platform": ["iOS"],
                        "CreationDate": now - timedelta(days=1),
                        "ExpirationDate": now + timedelta(days=200),
                        "ProvisionedDevices": [DEVICE_UDID],
                        "Entitlements": ent,
                        "DeveloperCertificates": [cert_der],
                    }
                )

            exact_xcent = {
                "application-identifier": expected_app_id,
                "com.apple.developer.team-identifier": TEAM_ID,
            }

            # 1. Scoped prefix wildcard passes for an entitlement-free .appex
            ios_release.decode_and_validate_profile(
                make_profile_bytes(f"{TEAM_ID}.com.example.*"),
                device_pin,
                exact_xcent,
                bundle_id=expected_bundle_id,
                required_app_groups=(),
                required_keychain_access_groups=(),
                requires_autofill_credential_provider=False,
                ctx=cfg,
                tmpdir=tmpdir,
                redactor=ios_release.Redactor(),
            )

            # 2. Rejected when required_app_groups is non-empty
            with self.assertRaises(ios_release.ReleaseError) as ctx:
                ios_release.decode_and_validate_profile(
                    make_profile_bytes(
                        f"{TEAM_ID}.com.example.*",
                        app_groups=["group.com.example.acme.shared"],
                    ),
                    device_pin,
                    exact_xcent,
                    bundle_id=expected_bundle_id,
                    required_app_groups=("group.com.example.acme.shared",),
                    required_keychain_access_groups=(),
                    requires_autofill_credential_provider=False,
                    ctx=cfg,
                    tmpdir=tmpdir,
                    redactor=ios_release.Redactor(),
                )
            self.assertEqual(ctx.exception.code, "profile_entitlements_refused")

            # 3. Rejected when requires_autofill_credential_provider is True
            with self.assertRaises(ios_release.ReleaseError) as ctx:
                ios_release.decode_and_validate_profile(
                    make_profile_bytes(f"{TEAM_ID}.com.example.*", autofill=True),
                    device_pin,
                    exact_xcent,
                    bundle_id=expected_bundle_id,
                    required_app_groups=(),
                    required_keychain_access_groups=(),
                    requires_autofill_credential_provider=True,
                    ctx=cfg,
                    tmpdir=tmpdir,
                    redactor=ios_release.Redactor(),
                )
            self.assertEqual(ctx.exception.code, "profile_entitlements_refused")

            # 4. Rejects <TEAM>.*, bare "*", and foreign-team wildcards even when entitlement-free
            for bad_app_id in (f"{TEAM_ID}.*", "*", "OTHER12345.com.example.*"):
                with self.assertRaises(ios_release.ReleaseError, msg=f"bad_app_id={bad_app_id}") as ctx:
                    ios_release.decode_and_validate_profile(
                        make_profile_bytes(bad_app_id),
                        device_pin,
                        exact_xcent,
                        bundle_id=expected_bundle_id,
                        required_app_groups=(),
                        required_keychain_access_groups=(),
                        requires_autofill_credential_provider=False,
                        ctx=cfg,
                        tmpdir=tmpdir,
                        redactor=ios_release.Redactor(),
                    )
                self.assertEqual(ctx.exception.code, "profile_entitlements_refused")

            # 5. .xcent / post-sign entitlement validation STILL requires exact application-identifier
            with self.assertRaises(ios_release.ReleaseError) as ctx:
                ios_release.validate_target_entitlements(
                    {
                        "application-identifier": f"{TEAM_ID}.com.example.*",
                        "com.apple.developer.team-identifier": TEAM_ID,
                    },
                    team_id=TEAM_ID,
                    bundle_id=expected_bundle_id,
                    required_app_groups=(),
                    required_keychain_access_groups=(),
                    requires_autofill_credential_provider=False,
                    source="widget.xcent",
                )
            self.assertEqual(ctx.exception.code, "entitlements_refused")

    def test_embedded_frameworks_validation_and_inside_out_signing_order(self) -> None:
        # 1. Spec validation for allowed_embedded_frameworks and required_associated_domains
        spec_dict = make_spec_dict(with_extensions=True)
        spec_dict["app"]["allowed_embedded_frameworks"] = [
            "RuntimeEngine.framework",
            "OptionalKit.framework",
        ]
        spec_dict["app"]["required_associated_domains"] = [
            "applinks:app.example.com",
            "webcredentials:app.example.com",
        ]
        spec = ios_release.parse_delivery_spec(spec_dict, ios_release.Redactor())
        self.assertEqual(
            spec.app.allowed_embedded_frameworks,
            ("RuntimeEngine.framework", "OptionalKit.framework"),
        )
        self.assertEqual(
            spec.app.required_associated_domains,
            ("applinks:app.example.com", "webcredentials:app.example.com"),
        )

        # Invalid framework specs rejected
        for bad_fws in (
            ["BadName"],
            [".framework"],
            ["../Escape.framework"],
            ["RuntimeEngine.framework", "runtimeengine.framework"],
            [f"Fw{i}.framework" for i in range(33)],
        ):
            bad_spec = make_spec_dict(with_extensions=False)
            bad_spec["app"]["allowed_embedded_frameworks"] = bad_fws
            with self.assertRaises(ios_release.ReleaseError) as ctx:
                ios_release.parse_delivery_spec(bad_spec, ios_release.Redactor())
            self.assertEqual(ctx.exception.code, "spec_invalid")

        # Invalid associated domain specs rejected
        for bad_doms in (
            ["unknown:app.example.com"],
            ["applinks:*"],
            ["applinks:*.com"],
            ["applinks:APP.example.com"],
            ["applinks:app.example.com/path"],
            ["applinks:app.example.com", "applinks:app.example.com"],
            [f"applinks:app{i}.example.com" for i in range(33)],
        ):
            bad_spec = make_spec_dict(with_extensions=False)
            bad_spec["app"]["required_associated_domains"] = bad_doms
            with self.assertRaises(ios_release.ReleaseError) as ctx:
                ios_release.parse_delivery_spec(bad_spec, ios_release.Redactor())
            self.assertEqual(ctx.exception.code, "spec_invalid")

        # 2. Member policy checks for Frameworks/
        ext_by_name = {ext.bundle_name: ext for ext in spec.app.extensions}
        no_fw_spec = ios_release.parse_delivery_spec(make_spec_dict(with_extensions=False), ios_release.Redactor())
        with self.assertRaises(ios_release.ReleaseError) as ctx:
            ios_release._validate_bundle_member_policy(
                "Acme.app/Frameworks/RuntimeEngine.framework/Info.plist",
                "file",
                0o644,
                b"<plist/>",
                app=no_fw_spec.app,
                ext_by_name={},
                allow_signed_artifacts=False,
            )
        self.assertEqual(ctx.exception.code, "nested_code_refused")

        # Allowlisted framework _CodeSignature allowed ONLY when allow_signed_artifacts=True
        ios_release._validate_bundle_member_policy(
            "Acme.app/Frameworks/RuntimeEngine.framework/_CodeSignature/CodeResources",
            "file",
            0o644,
            b"<plist/>",
            app=spec.app,
            ext_by_name=ext_by_name,
            allow_signed_artifacts=True,
        )
        for bad_path, expected_code, allow_signed in (
            ("Acme.app/Frameworks/RuntimeEngine.framework/_CodeSignature/CodeResources", "archive_unsafe", False),
            ("Acme.app/Frameworks/RuntimeEngine.framework/Sub/_CodeSignature/CodeResources", "archive_unsafe", True),
            ("Acme.app/Frameworks/RuntimeEngine.framework/_codesignature/CodeResources", "archive_unsafe", True),
            ("Acme.app/Frameworks/Unlisted.framework/Info.plist", "nested_code_refused", False),
            ("Acme.app/frameworks/RuntimeEngine.framework/Info.plist", "nested_code_refused", False),
            ("Acme.app/Frameworks/RuntimeEngine.framework/embedded.mobileprovision", "nested_code_refused", True),
            ("Acme.app/Frameworks/RuntimeEngine.framework/helper.sh", "nested_code_refused", False),
            ("Acme.app/Frameworks/RuntimeEngine.framework/Nested.framework/Info.plist", "nested_code_refused", False),
            ("Acme.app/Frameworks/RuntimeEngine.framework/extra.dylib", "nested_code_refused", False),
        ):
            with self.assertRaises(ios_release.ReleaseError, msg=bad_path) as ctx:
                ios_release._validate_bundle_member_policy(
                    bad_path,
                    "file",
                    0o644,
                    b"data",
                    app=spec.app,
                    ext_by_name=ext_by_name,
                    allow_signed_artifacts=allow_signed,
                )
            self.assertEqual(ctx.exception.code, expected_code)

        # MH_DYLIB vs MH_EXECUTE enforcement
        exec_bin = build_arm64_ios_macho(filetype=ios_release.MH_EXECUTE)
        dylib_bin = build_arm64_ios_macho(filetype=ios_release.MH_DYLIB)
        ios_release.inspect_ios_arm64_macho(dylib_bin, require_ios_platform=True, expected_filetype=ios_release.MH_DYLIB)
        with self.assertRaises(ios_release.ReleaseError) as ctx:
            ios_release.inspect_ios_arm64_macho(exec_bin, require_ios_platform=True, expected_filetype=ios_release.MH_DYLIB)
        self.assertEqual(ctx.exception.code, "macho_invalid")
        with self.assertRaises(ios_release.ReleaseError) as ctx:
            ios_release.inspect_ios_arm64_macho(dylib_bin, require_ios_platform=True, expected_filetype=ios_release.MH_EXECUTE)
        self.assertEqual(ctx.exception.code, "macho_invalid")

        # Framework Info.plist checks (including hyphen-prefixed CocoaPods/SwiftPM bundle IDs)
        valid_fw_plist = plistlib.dumps({
            "CFBundleIdentifier": "com.example.RuntimeEngine",
            "CFBundleExecutable": "RuntimeEngine",
            "CFBundlePackageType": "FMWK",
            "CFBundleSupportedPlatforms": ["iPhoneOS"],
        })
        ios_release.validate_framework_info_plist(valid_fw_plist, "RuntimeEngine.framework")
        for valid_fw_id in ("-pkg.ExampleLib", "org.example.-sub-1._lib2"):
            ios_release.validate_framework_info_plist(
                plistlib.dumps({
                    "CFBundleIdentifier": valid_fw_id,
                    "CFBundleExecutable": "ExampleKit",
                    "CFBundlePackageType": "FMWK",
                    "DTPlatformName": "iphoneos",
                }),
                "ExampleKit.framework",
            )
        for bad_fw_id in (
            "",
            "-",
            "-.ExampleLib",
            "--.ExampleLib",
            "__.ExampleLib",
            "com.-.ExampleLib",
            "..",
            ".foo.bar",
            "foo.bar.",
            "foo..bar",
            "singlelabel",
            "foo bar.ExampleLib",
            "com.exämple.ExampleLib",
            "com.example.ExampleLib\n",
            "com." + ("a" * 252),
        ):
            with self.assertRaises(ios_release.ReleaseError, msg=f"bad_fw_id={bad_fw_id!r}") as ctx:
                ios_release.validate_framework_info_plist(
                    plistlib.dumps({
                        "CFBundleIdentifier": bad_fw_id,
                        "CFBundleExecutable": "ExampleKit",
                        "CFBundlePackageType": "FMWK",
                    }),
                    "ExampleKit.framework",
                )
            self.assertEqual(ctx.exception.code, "info_plist_mismatch")
        for bad_plist_dict, expected_code in (
            ({"CFBundleIdentifier": "com.example.RuntimeEngine", "CFBundleExecutable": "RuntimeEngine", "CFBundlePackageType": "APPL"}, "info_plist_mismatch"),
            ({"CFBundleIdentifier": "com.example.RuntimeEngine", "CFBundleExecutable": "Wrong", "CFBundlePackageType": "FMWK"}, "info_plist_mismatch"),
            ({"CFBundleExecutable": "RuntimeEngine", "CFBundlePackageType": "FMWK"}, "info_plist_mismatch"),
            ({"CFBundleIdentifier": "com.example.RuntimeEngine", "CFBundleExecutable": "RuntimeEngine", "CFBundlePackageType": "FMWK", "NSExtension": {}}, "nested_code_refused"),
            ({"CFBundleIdentifier": "com.example.RuntimeEngine", "CFBundleExecutable": "RuntimeEngine", "CFBundlePackageType": "FMWK", "CFBundleSupportedPlatforms": ["iPhoneSimulator"]}, "info_plist_wrong_platform"),
            ({"CFBundleIdentifier": "-pkg.ExampleLib", "CFBundleExecutable": "RuntimeEngine", "CFBundlePackageType": "FMWK", "DTPlatformName": 1}, "info_plist_wrong_platform"),
            ({"CFBundleIdentifier": "-pkg.ExampleLib", "CFBundleExecutable": "RuntimeEngine", "CFBundlePackageType": "FMWK", "DTPlatformName": ["iphoneos"]}, "info_plist_wrong_platform"),
            ({"CFBundleIdentifier": "-pkg.ExampleLib", "CFBundleExecutable": "RuntimeEngine", "CFBundlePackageType": "FMWK", "DTPlatformName": "iphonesimulator"}, "info_plist_wrong_platform"),
        ):
            with self.assertRaises(ios_release.ReleaseError) as ctx:
                ios_release.validate_framework_info_plist(plistlib.dumps(bad_plist_dict), "RuntimeEngine.framework")
            self.assertEqual(ctx.exception.code, expected_code)

        # 3. Full end-to-end execute_release with embedded framework + extensions + associated domains
        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()
            os.chmod(root, 0o700)
            home = root / "home"
            config_dir = home / ".config" / "acme-ios-signing"
            state_dir = home / ".local" / "state" / "acme-ios-signing" / "acme-ios" / "primary-phone"
            keychain = home / "Library" / "Keychains" / "login.keychain-db"
            bins = root / "bin"
            tmp_parent = root / "tmp"
            for d in (home, config_dir, keychain.parent, bins, tmp_parent):
                d.mkdir(parents=True, exist_ok=True)
                os.chmod(d, 0o700)
            keychain.write_bytes(b"fake-keychain")
            os.chmod(keychain, 0o600)

            now = datetime(2026, 6, 1, 12, 0, 0, tzinfo=timezone.utc)
            cert_cn = f"Apple Development: Acme Builder ({TEAM_ID})"
            cert_der = make_test_x509_der(cert_cn, TEAM_ID, now - timedelta(days=30), now + timedelta(days=300))
            cert_sha1 = hashlib.sha1(cert_der).hexdigest().upper()

            def write_profile_and_xcent(
                prof_name: str,
                xcent_name: str,
                bundle_id: str,
                app_groups: list[str],
                kags: list[str],
                autofill: bool,
                associated_domains: list[str] | None = None,
            ) -> None:
                xcent: dict = {
                    "application-identifier": f"{TEAM_ID}.{bundle_id}",
                    "com.apple.developer.team-identifier": TEAM_ID,
                }
                if app_groups:
                    xcent["com.apple.security.application-groups"] = app_groups
                if kags:
                    xcent["keychain-access-groups"] = kags
                if autofill:
                    xcent[ios_release.AUTOFILL_ENTITLEMENT_KEY] = True
                if associated_domains:
                    xcent[ios_release.ASSOCIATED_DOMAINS_ENTITLEMENT_KEY] = associated_domains
                xp = config_dir / xcent_name
                xp.write_bytes(plistlib.dumps(xcent))
                os.chmod(xp, 0o600)

                prof_ent = dict(xcent)
                if "keychain-access-groups" not in prof_ent:
                    prof_ent["keychain-access-groups"] = [f"{TEAM_ID}.*"]
                if associated_domains:
                    # Apple iOS provisioning profiles encode Associated Domains grant as "*"
                    prof_ent[ios_release.ASSOCIATED_DOMAINS_ENTITLEMENT_KEY] = "*"
                prof_plist = {
                    "UUID": "22222222-3333-4444-5555-666666666666",
                    "Name": f"Profile {bundle_id}",
                    "TeamIdentifier": [TEAM_ID],
                    "ApplicationIdentifierPrefix": [TEAM_ID],
                    "Platform": ["iOS"],
                    "CreationDate": now - timedelta(days=1),
                    "ExpirationDate": now + timedelta(days=200),
                    "ProvisionedDevices": [DEVICE_UDID],
                    "Entitlements": prof_ent,
                    "DeveloperCertificates": [cert_der],
                }
                pp = config_dir / prof_name
                pp.write_bytes(plistlib.dumps(prof_plist))
                os.chmod(pp, 0o600)

            write_profile_and_xcent(
                "acme.mobileprovision",
                "acme-release.xcent",
                "com.example.acme.ios",
                ["group.com.example.acme.shared"],
                [f"{TEAM_ID}.com.example.acme.shared"],
                False,
                ["applinks:app.example.com", "webcredentials:app.example.com"],
            )
            write_profile_and_xcent(
                "acme-autofill.mobileprovision",
                "acme-autofill.xcent",
                "com.example.acme.ios.autofill",
                ["group.com.example.acme.shared"],
                [f"{TEAM_ID}.com.example.acme.shared"],
                True,
            )
            write_profile_and_xcent(
                "acme-safari.mobileprovision",
                "acme-safari.xcent",
                "com.example.acme.ios.safari",
                ["group.com.example.acme.shared"],
                [],
                False,
            )

            outer_plist = plistlib.dumps({
                "CFBundleIdentifier": "com.example.acme.ios",
                "CFBundleExecutable": "Acme",
                "CFBundlePackageType": "APPL",
                "CFBundleDisplayName": "Acme",
                "CFBundleShortVersionString": "2.1.0",
                "CFBundleVersion": "106",
                "OrbitAppCommit": SAMPLE_COMMIT,
                "CFBundleSupportedPlatforms": ["iPhoneOS"],
            })
            af_plist = plistlib.dumps({
                "CFBundleIdentifier": "com.example.acme.ios.autofill",
                "CFBundleExecutable": "AcmeAutoFill",
                "CFBundlePackageType": "XPC!",
                "CFBundleVersion": "106",
                "NSExtension": {"NSExtensionPointIdentifier": "com.apple.authentication-services-credential-provider-ui"},
            })
            sf_plist = plistlib.dumps({
                "CFBundleIdentifier": "com.example.acme.ios.safari",
                "CFBundleExecutable": "AcmeSafari",
                "CFBundlePackageType": "XPC!",
                "CFBundleVersion": "106",
                "NSExtension": {"NSExtensionPointIdentifier": "com.apple.Safari.web-extension"},
            })

            file_entries = [
                ("Acme.app/Info.plist", outer_plist, 0o644),
                ("Acme.app/Acme", exec_bin, 0o755),
                ("Acme.app/Frameworks/RuntimeEngine.framework/Info.plist", valid_fw_plist, 0o644),
                ("Acme.app/Frameworks/RuntimeEngine.framework/RuntimeEngine", dylib_bin, 0o755),
                ("Acme.app/Frameworks/RuntimeEngine.framework/PrivacyInfo.xcprivacy", b"<plist/>", 0o644),
                ("Acme.app/PlugIns/AcmeAutoFill.appex/Info.plist", af_plist, 0o644),
                ("Acme.app/PlugIns/AcmeAutoFill.appex/AcmeAutoFill", exec_bin, 0o755),
                ("Acme.app/PlugIns/AcmeSafari.appex/Info.plist", sf_plist, 0o644),
                ("Acme.app/PlugIns/AcmeSafari.appex/AcmeSafari", exec_bin, 0o755),
                ("Acme.app/PlugIns/AcmeSafari.appex/background.js", b"console.log(1);", 0o644),
                ("Acme.app/PlugIns/AcmeSafari.appex/WebAssets.bundle/icon.png", b"PNG", 0o644),
            ]
            dirs = [
                "Acme.app/",
                "Acme.app/Frameworks/",
                "Acme.app/Frameworks/RuntimeEngine.framework/",
                "Acme.app/PlugIns/",
                "Acme.app/PlugIns/AcmeAutoFill.appex/",
                "Acme.app/PlugIns/AcmeSafari.appex/",
                "Acme.app/PlugIns/AcmeSafari.appex/WebAssets.bundle/",
            ]
            zbuf = io.BytesIO()
            with zipfile.ZipFile(zbuf, "w", compression=zipfile.ZIP_STORED) as zf:
                for d in dirs:
                    zi = zipfile.ZipInfo(d)
                    zi.create_system = 3
                    zi.external_attr = (stat.S_IFDIR | 0o755) << 16
                    zf.writestr(zi, b"")
                for fpath, fdata, fmode in file_entries:
                    zi = zipfile.ZipInfo(fpath)
                    zi.create_system = 3
                    zi.external_attr = (stat.S_IFREG | fmode) << 16
                    zf.writestr(zi, fdata)
            zip_bytes = zbuf.getvalue()
            zip_sha = hashlib.sha256(zip_bytes).hexdigest()

            artifact_path = root / "unsigned.zip"
            artifact_path.write_bytes(zip_bytes)
            os.chmod(artifact_path, 0o600)

            evidence_doc = {
                "schema": ios_release.SCHEMA_EVIDENCE,
                "target_id": "acme-ios",
                "device_alias": "primary-phone",
                "release_id": f"acme-ios-{SAMPLE_COMMIT}",
                "created_at": now.strftime("%Y-%m-%dT%H:%M:%SZ"),
                "source": {
                    "repository": "acme/mobile-app",
                    "commit": SAMPLE_COMMIT,
                    "ci_artifact_id": 124,
                    "ci_unsigned_sha256": zip_sha,
                    "build_host": "ci-run-100-attempt-1",
                },
                "checks": {
                    "ci_verified": True,
                    "ci_run_id": 100,
                    "ci_run_attempt": 1,
                    "ci_head_sha": SAMPLE_COMMIT,
                },
                "artifact": {
                    "filename": "acme-ios-2.1.0-106-unsigned.zip",
                    "bundle_name": "Acme.app",
                    "bundle_id": "com.example.acme.ios",
                    "marketing_version": "2.1.0",
                    "build_number": "106",
                    "sha256": zip_sha,
                    "size_bytes": len(zip_bytes),
                    "signed": False,
                    "files": [
                        {
                            "path": p,
                            "sha256": hashlib.sha256(b).hexdigest(),
                            "size_bytes": len(b),
                            "mode": f"{m:04o}",
                        }
                        for p, b, m in file_entries
                    ],
                },
            }
            ev_bytes = json.dumps(evidence_doc).encode("utf-8")
            ev_sha = hashlib.sha256(ev_bytes).hexdigest()
            evidence_path = root / "evidence.json"
            evidence_path.write_bytes(ev_bytes)
            os.chmod(evidence_path, 0o600)

            sign_log = root / "codesign.log"
            install_flag = root / "installed.flag"

            write_exec_script(bins / "sysctl", "print('0')")
            write_exec_script(bins / "scutil", "print('delivery-mac')")
            write_exec_script(bins / "hostname", "print('delivery-mac')")
            write_exec_script(
                bins / "security",
                f"""
import sys
from pathlib import Path
args = sys.argv[1:]
if args[0] == 'cms':
    i = args.index('-i')
    sys.stdout.buffer.write(Path(args[i + 1]).read_bytes())
elif args[0] == 'find-identity':
    print('  1) {cert_sha1} "{cert_cn}"')
else:
    sys.exit(1)
""",
            )
            write_exec_script(
                bins / "ditto",
                """
import os, shutil, stat, sys, zipfile
from pathlib import Path
args = sys.argv[1:]
if '-x' in args:
    src, dst = Path(args[-2]), Path(args[-1])
    with zipfile.ZipFile(src, 'r') as zf:
        for info in zf.infolist():
            out = dst / info.filename
            if info.is_dir():
                out.mkdir(parents=True, exist_ok=True)
            else:
                out.parent.mkdir(parents=True, exist_ok=True)
                out.write_bytes(zf.read(info.filename))
                os.chmod(out, (info.external_attr >> 16) & 0o777)
elif '-c' in args:
    src, dst = Path(args[-2]), Path(args[-1])
    with zipfile.ZipFile(dst, 'w', compression=zipfile.ZIP_STORED) as zf:
        for cur, dirs, files in os.walk(src):
            dirs.sort(); files.sort()
            rel_dir = Path(cur).relative_to(src.parent).as_posix() + '/'
            zi = zipfile.ZipInfo(rel_dir)
            zi.create_system = 3
            zi.external_attr = (stat.S_IFDIR | 0o755) << 16
            zf.writestr(zi, b'')
            for f in files:
                p = Path(cur) / f
                rel = p.relative_to(src.parent).as_posix()
                mode = os.lstat(p).st_mode & 0o777
                zi = zipfile.ZipInfo(rel)
                zi.create_system = 3
                zi.external_attr = (stat.S_IFREG | mode) << 16
                zf.writestr(zi, p.read_bytes())
else:
    src, dst = Path(args[-2]), Path(args[-1])
    shutil.copytree(src, dst)
""",
            )
            write_exec_script(
                bins / "codesign",
                f"""
import os, plistlib, sys
from pathlib import Path
args = sys.argv[1:]
log = Path({str(sign_log)!r})
if '--force' in args and '--sign' in args:
    target = Path(args[-1])
    has_ent = '--entitlements' in args
    with log.open('a', encoding='utf-8') as f:
        f.write(f'SIGN:{{target.name}}:ent={{int(has_ent)}}\\n')
    cs_dir = target / '_CodeSignature'
    cs_dir.mkdir(exist_ok=True)
    if has_ent:
        xcent = Path(args[args.index('--entitlements') + 1])
        (cs_dir / 'CodeResources').write_bytes(xcent.read_bytes())
    else:
        (cs_dir / 'CodeResources').write_bytes(b'<plist/>')
    os.chmod(cs_dir / 'CodeResources', 0o644)
elif '--verify' in args:
    target = Path(args[-1])
    with log.open('a', encoding='utf-8') as f:
        f.write(f'VERIFY:{{target.name}}:deep={{int("--deep" in args)}}\\n')
elif '-dvv' in args:
    target = Path(args[-1])
    info = plistlib.loads((target / 'Info.plist').read_bytes())
    bid = info['CFBundleIdentifier']
    sys.stderr.write(f'Identifier={{bid}}\\nTeamIdentifier={TEAM_ID}\\n')
    sys.stderr.write('Authority={cert_cn}\\n')
    sys.stderr.write('Authority=Apple Worldwide Developer Relations Certification Authority\\n')
    sys.stderr.write('Authority=Apple Root CA\\n')
elif '-d' in args and '--entitlements' in args:
    target = Path(args[-1])
    sys.stdout.buffer.write((target / '_CodeSignature' / 'CodeResources').read_bytes())
elif '--remove-signature' in args:
    pass
else:
    sys.exit(1)
""",
            )
            write_exec_script(
                bins / "xcrun",
                f"""
import json, sys
from pathlib import Path
args = sys.argv[1:]
out = Path(args[args.index('--json-output') + 1])
flag = Path({str(install_flag)!r})
if args[1:3] == ['list', 'devices']:
    payload = {{
        'info': {{'outcome': 'success'}},
        'result': {{
            'devices': [{{
                'identifier': {COREDEVICE_ID!r},
                'properties': {{
                    'hardware': {{'udid': {DEVICE_UDID!r}, 'fidelity': 'physical', 'osPlatform': 'iOS', 'productFamily': 'iPhone'}},
                    'state': {{'name': 'Acme Test Phone', 'bootState': 'booted', 'developerModeStatus': {{'enabled': {{'mode': 1}}}}}},
                    'connection': {{'pairingState': 'paired', 'state': 'connected'}},
                }},
            }}],
        }},
    }}
elif args[1:4] == ['device', 'info', 'apps']:
    apps = []
    if flag.exists():
        apps.append({{'bundleIdentifier': 'com.example.acme.ios', 'builtByDeveloper': True, 'version': '2.1.0', 'bundleVersion': '106'}})
    payload = {{
        'info': {{'outcome': 'success'}},
        'result': {{
            'deviceIdentifier': {COREDEVICE_ID!r},
            'matchingBundleIdentifier': 'com.example.acme.ios',
            'apps': apps,
        }},
    }}
elif args[1:4] == ['device', 'install', 'app']:
    flag.write_text('installed', encoding='utf-8')
    payload = {{'info': {{'outcome': 'success'}}, 'result': {{}}}}
else:
    sys.exit(1)
out.write_text(json.dumps(payload), encoding='utf-8')
""",
            )

            ctx = ios_release.RuntimeConfig(
                platform="darwin",
                uid=os.getuid(),
                home=home,
                config_dir=config_dir,
                state_dir=state_dir,
                login_keychain=keychain,
                temp_parent=tmp_parent,
                codesign_bin=bins / "codesign",
                security_bin=bins / "security",
                ditto_bin=bins / "ditto",
                xcrun_bin=bins / "xcrun",
                scutil_bin=bins / "scutil",
                sysctl_bin=bins / "sysctl",
                hostname_bin=bins / "hostname",
                spec=spec,
                now_utc=now,
            )

            exit_code, result = ios_release.execute_release(
                artifact_path=artifact_path,
                evidence_path=evidence_path,
                expected_sha256=zip_sha,
                expected_evidence_sha256=ev_sha,
                ctx=ctx,
            )
            self.assertEqual(exit_code, ios_release.EXIT_OK, f"release failed: {result}")
            self.assertEqual(result["status"], "installed")

            log_lines = sign_log.read_text(encoding="utf-8").splitlines()
            sign_lines = [line.split(":", 1)[1] for line in log_lines if line.startswith("SIGN:")]
            self.assertEqual(
                sign_lines,
                [
                    "RuntimeEngine.framework:ent=0",
                    "AcmeAutoFill.appex:ent=1",
                    "AcmeSafari.appex:ent=1",
                    "Acme.app:ent=1",
                ],
            )
            verify_lines = [line.split(":", 1)[1] for line in log_lines if line.startswith("VERIFY:")]
            self.assertEqual(
                verify_lines,
                [
                    "RuntimeEngine.framework:deep=0",
                    "AcmeAutoFill.appex:deep=0",
                    "AcmeSafari.appex:deep=0",
                    "Acme.app:deep=1",
                ],
            )

    def test_associated_domains_xcent_and_profile_validation(self) -> None:
        bundle_id = "com.example.acme.ios"
        app_id = f"{TEAM_ID}.{bundle_id}"
        required = ("applinks:app.example.com", "webcredentials:app.example.com")

        base_xcent = {
            "application-identifier": app_id,
            "com.apple.developer.team-identifier": TEAM_ID,
        }

        # 1. When required_associated_domains is empty, declaring associated-domains is refused.
        with self.assertRaises(ios_release.ReleaseError) as ctx:
            ios_release.validate_target_entitlements(
                {**base_xcent, ios_release.ASSOCIATED_DOMAINS_ENTITLEMENT_KEY: list(required)},
                team_id=TEAM_ID,
                bundle_id=bundle_id,
                required_app_groups=(),
                required_keychain_access_groups=(),
                requires_autofill_credential_provider=False,
                required_associated_domains=(),
                source="acme.xcent",
            )
        self.assertEqual(ctx.exception.code, "entitlements_refused")

        # 2. When required_associated_domains is set, exact match passes; missing/extra/wildcard/duplicate refused.
        ios_release.validate_target_entitlements(
            {**base_xcent, ios_release.ASSOCIATED_DOMAINS_ENTITLEMENT_KEY: list(required)},
            team_id=TEAM_ID,
            bundle_id=bundle_id,
            required_app_groups=(),
            required_keychain_access_groups=(),
            requires_autofill_credential_provider=False,
            required_associated_domains=required,
            source="acme.xcent",
        )
        for bad_ent in (
            dict(base_xcent),  # missing key
            {**base_xcent, ios_release.ASSOCIATED_DOMAINS_ENTITLEMENT_KEY: ["applinks:app.example.com"]},
            {**base_xcent, ios_release.ASSOCIATED_DOMAINS_ENTITLEMENT_KEY: [*required, "applinks:extra.example.com"]},
            {**base_xcent, ios_release.ASSOCIATED_DOMAINS_ENTITLEMENT_KEY: ["*"]},
            {**base_xcent, ios_release.ASSOCIATED_DOMAINS_ENTITLEMENT_KEY: "*"},
            {**base_xcent, ios_release.ASSOCIATED_DOMAINS_ENTITLEMENT_KEY: [required[0], required[0], required[1]]},
        ):
            with self.assertRaises(ios_release.ReleaseError) as ctx:
                ios_release.validate_target_entitlements(
                    bad_ent,
                    team_id=TEAM_ID,
                    bundle_id=bundle_id,
                    required_app_groups=(),
                    required_keychain_access_groups=(),
                    requires_autofill_credential_provider=False,
                    required_associated_domains=required,
                    source="acme.xcent",
                )
            self.assertEqual(ctx.exception.code, "entitlements_refused")

        # 3. Provisioning profile validation for associated domains ("*", ["*"], exact/pattern lists, and refusals).
        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()
            os.chmod(root, 0o700)
            bins = root / "bin"
            tmpdir = root / "tmp"
            for d in (bins, tmpdir):
                d.mkdir(parents=True, exist_ok=True)
                os.chmod(d, 0o700)

            now = datetime(2026, 6, 1, 12, 0, 0, tzinfo=timezone.utc)
            cert_cn = f"Apple Development: Acme Builder ({TEAM_ID})"
            cert_der = make_test_x509_der(cert_cn, TEAM_ID, now - timedelta(days=30), now + timedelta(days=300))

            write_exec_script(
                bins / "security",
                """
import sys
from pathlib import Path
args = sys.argv[1:]
if args[0] == 'cms':
    i = args.index('-i')
    sys.stdout.buffer.write(Path(args[i + 1]).read_bytes())
else:
    sys.exit(1)
""",
            )
            spec = ios_release.parse_delivery_spec(make_spec_dict(with_extensions=False), ios_release.Redactor())
            cfg = ios_release.RuntimeConfig(
                platform="darwin",
                uid=os.getuid(),
                home=root,
                config_dir=root,
                state_dir=root,
                login_keychain=root / "login.keychain-db",
                temp_parent=tmpdir,
                codesign_bin=Path("/usr/bin/codesign"),
                security_bin=bins / "security",
                ditto_bin=Path("/usr/bin/ditto"),
                xcrun_bin=Path("/usr/bin/xcrun"),
                scutil_bin=Path("/usr/sbin/scutil"),
                sysctl_bin=Path("/usr/sbin/sysctl"),
                hostname_bin=Path("/bin/hostname"),
                spec=spec,
                now_utc=now,
            )
            device_pin = ios_release.DevicePin(
                alias="primary-phone",
                device_name="Acme Test Phone",
                udid=DEVICE_UDID,
                core_device_identifier=COREDEVICE_ID,
            )

            def make_prof(
                *,
                profile_app_id: str = app_id,
                domains_val: object = None,
                extra_ent: dict | None = None,
            ) -> bytes:
                ent: dict = {
                    "application-identifier": profile_app_id,
                    "com.apple.developer.team-identifier": TEAM_ID,
                    "keychain-access-groups": [f"{TEAM_ID}.*"],
                }
                if domains_val is not None:
                    ent[ios_release.ASSOCIATED_DOMAINS_ENTITLEMENT_KEY] = domains_val
                if extra_ent:
                    ent.update(extra_ent)
                return plistlib.dumps({
                    "UUID": "44444444-5555-6666-7777-888888888888",
                    "Name": "Acme Associated Domains Profile",
                    "TeamIdentifier": [TEAM_ID],
                    "ApplicationIdentifierPrefix": [TEAM_ID],
                    "Platform": ["iOS"],
                    "CreationDate": now - timedelta(days=1),
                    "ExpirationDate": now + timedelta(days=200),
                    "ProvisionedDevices": [DEVICE_UDID],
                    "Entitlements": ent,
                    "DeveloperCertificates": [cert_der],
                })

            valid_xcent = {**base_xcent, ios_release.ASSOCIATED_DOMAINS_ENTITLEMENT_KEY: list(required)}

            # Accepted profile formats: "*", ["*"], exact list, pattern list
            for good_val in (
                "*",
                ["*"],
                ["applinks:app.example.com", "webcredentials:app.example.com"],
                ["applinks:*.example.com", "webcredentials:app.example.com"],
            ):
                ios_release.decode_and_validate_profile(
                    make_prof(domains_val=good_val),
                    device_pin,
                    valid_xcent,
                    bundle_id=bundle_id,
                    required_app_groups=(),
                    required_keychain_access_groups=(),
                    requires_autofill_credential_provider=False,
                    required_associated_domains=required,
                    ctx=cfg,
                    tmpdir=tmpdir,
                    redactor=ios_release.Redactor(),
                )

            # Refused when profile lacks associated domains or doesn't cover all required domains
            for bad_val in (
                None,
                [],
                ["applinks:app.example.com"],
                ["applinks:other.example.com", "webcredentials:app.example.com"],
                "applinks:app.example.com",
            ):
                with self.assertRaises(ios_release.ReleaseError, msg=f"bad_val={bad_val!r}") as ctx:
                    ios_release.decode_and_validate_profile(
                        make_prof(domains_val=bad_val),
                        device_pin,
                        valid_xcent,
                        bundle_id=bundle_id,
                        required_app_groups=(),
                        required_keychain_access_groups=(),
                        requires_autofill_credential_provider=False,
                        required_associated_domains=required,
                        ctx=cfg,
                        tmpdir=tmpdir,
                        redactor=ios_release.Redactor(),
                    )
                self.assertEqual(ctx.exception.code, "profile_entitlements_refused")

            # Refused when profile has "*" on associated-domains while policy did NOT opt in
            with self.assertRaises(ios_release.ReleaseError) as ctx:
                ios_release.decode_and_validate_profile(
                    make_prof(domains_val="*"),
                    device_pin,
                    base_xcent,
                    bundle_id=bundle_id,
                    required_app_groups=(),
                    required_keychain_access_groups=(),
                    requires_autofill_credential_provider=False,
                    required_associated_domains=(),
                    ctx=cfg,
                    tmpdir=tmpdir,
                    redactor=ios_release.Redactor(),
                )
            self.assertEqual(ctx.exception.code, "profile_entitlements_refused")

            # Refused when profile uses wildcard application-identifier while required_associated_domains is non-empty
            with self.assertRaises(ios_release.ReleaseError) as ctx:
                ios_release.decode_and_validate_profile(
                    make_prof(profile_app_id=f"{TEAM_ID}.com.example.*", domains_val="*"),
                    device_pin,
                    valid_xcent,
                    bundle_id=bundle_id,
                    required_app_groups=(),
                    required_keychain_access_groups=(),
                    requires_autofill_credential_provider=False,
                    required_associated_domains=required,
                    ctx=cfg,
                    tmpdir=tmpdir,
                    redactor=ios_release.Redactor(),
                )
            self.assertEqual(ctx.exception.code, "profile_entitlements_refused")

            # Bare "*" on an unrelated profile entitlement is STILL refused even with associated domains enabled
            with self.assertRaises(ios_release.ReleaseError) as ctx:
                ios_release.decode_and_validate_profile(
                    make_prof(domains_val="*", extra_ent={"keychain-access-groups": ["*"]}),
                    device_pin,
                    valid_xcent,
                    bundle_id=bundle_id,
                    required_app_groups=(),
                    required_keychain_access_groups=(),
                    requires_autofill_credential_provider=False,
                    required_associated_domains=required,
                    ctx=cfg,
                    tmpdir=tmpdir,
                    redactor=ios_release.Redactor(),
                )
            self.assertEqual(ctx.exception.code, "profile_entitlements_refused")


if __name__ == "__main__":
    unittest.main()
