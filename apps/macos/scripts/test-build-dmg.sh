#!/usr/bin/env bash
# Offline + native verification suite for `verify-agent-signature.py` and `build-dmg.sh`.
# Runs on both Linux (offline stubs) and macOS (offline stubs + real `/usr/bin/codesign` checks).
# Called by `apps/macos/scripts/test-ipc.sh` in CI (`macos-ipc.yml`).
set -euo pipefail

SCRIPTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
APP_DIR="$(cd "$SCRIPTS_DIR/.." && pwd)"
VERIFY_SCRIPT="$SCRIPTS_DIR/verify-agent-signature.py"
BUILD_DMG="$SCRIPTS_DIR/build-dmg.sh"

command -v python3 >/dev/null 2>&1 || { echo "test-build-dmg: python3 is required" >&2; exit 1; }

WORK="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/orbit-build-dmg-tests.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

FAILURES=0
fail() {
    echo "FAIL: $*" >&2
    FAILURES=$((FAILURES + 1))
}

echo "==> [1/3] Running Python unit tests for verify-agent-signature.py"
python3 - "$VERIFY_SCRIPT" <<'PY'
import hashlib
import importlib.util
import os
import pathlib
import sys
import tempfile
import unittest

script_path = sys.argv[1]
spec = importlib.util.spec_from_file_location("verify_agent_signature", script_path)
assert spec is not None and spec.loader is not None
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)


TEST_TEAM_ID = "TEAMID1234"
EXPECTED_REQ = mod.designated_requirement_for(mod.EXPECTED_IDENTIFIER, TEST_TEAM_ID)


def ok(stdout="", stderr=""):
    return mod.CodesignOutput(True, 0, stdout, stderr)


def fail_out(code, stderr):
    return mod.CodesignOutput(False, code, "", stderr)


def valid_details(binary):
    return (
        f"Executable={binary}\n"
        "Identifier=dev.hardimpact.orbit-agent\n"
        "Format=Mach-O thin (arm64)\n"
        "CodeDirectory v=20500 size=4096 flags=0x10000(runtime) hashes=120+2 location=embedded\n"
        "Signature size=9028\n"
        f"Authority=Developer ID Application: Example Corp ({TEST_TEAM_ID})\n"
        "Authority=Developer ID Certification Authority\n"
        "Authority=Apple Root CA\n"
        "Timestamp=Dec 15, 2026 at 12:00:00 PM\n"
        "Info.plist=not bound\n"
        f"TeamIdentifier={TEST_TEAM_ID}\n"
        "Runtime Version=15.0.0\n"
        "Sealed Resources=none\n"
        "Internal requirements count=1 size=216\n"
    )


def valid_requirement():
    req = (
        EXPECTED_REQ
        .replace("exists", "/* exists */")
        .replace(f'"{TEST_TEAM_ID}"', TEST_TEAM_ID)
    )
    return f"designated => {req}\n"


def make_valid_runner(binary, entitlements_stdout=""):
    details = valid_details(binary)
    req = valid_requirement()
    exe_stderr = f"Executable={binary}\n"

    def runner(args):
        argv = list(args)
        if len(argv) == 6 and argv[:4] == ["--verify", "--strict", "--verbose=2", "--test-requirement"]:
            return ok("", "valid on disk\nexplicit requirement satisfied\n")
        if argv == ["-dvv", binary]:
            return ok("", details)
        if argv == ["-d", "-r-", binary]:
            return ok(req, exe_stderr)
        if argv == ["-d", "--entitlements", "-", "--xml", binary]:
            return ok(entitlements_stdout, exe_stderr)
        raise AssertionError(f"unexpected codesign args: {argv!r}")

    return runner


class VerifyAgentSignatureTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.binary = pathlib.Path(self.tmp.name) / "orbit-agent"
        self.payload = b"\xcf\xfa\xed\xfe" + b"signed-agent-fixture-payload"
        self.binary.write_bytes(self.payload)
        self.sha256 = hashlib.sha256(self.payload).hexdigest()

    def tearDown(self):
        self.tmp.cleanup()

    def test_valid_developer_id_signature_and_exact_calls(self):
        calls = []
        base = make_valid_runner(str(self.binary))

        def recording(args):
            calls.append(list(args))
            return base(args)

        digest = mod.verify_binary(
            str(self.binary),
            expected_sha256=self.sha256,
            runner=recording,
            team_id=TEST_TEAM_ID,
        )
        self.assertEqual(digest, self.sha256)
        self.assertEqual(
            calls,
            [
                [
                    "--verify",
                    "--strict",
                    "--verbose=2",
                    "--test-requirement",
                    "=" + EXPECTED_REQ,
                    str(self.binary),
                ],
                ["-dvv", str(self.binary)],
                ["-d", "-r-", str(self.binary)],
                ["-d", "--entitlements", "-", "--xml", str(self.binary)],
            ],
        )

        for empty_plist in (
            '<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0">\n<dict/>\n</plist>\n',
            '\ufeff<plist version="1.0"><dict>\n</dict></plist>',
        ):
            mod.verify_binary(
                str(self.binary),
                expected_sha256=self.sha256,
                runner=make_valid_runner(str(self.binary), empty_plist),
                team_id=TEST_TEAM_ID,
            )

    def test_missing_team_id_fails_closed(self):
        prev = os.environ.pop(mod.TEAM_ID_ENV_VAR, None)
        try:
            with self.assertRaises(mod.SignatureError):
                mod.verify_binary(
                    str(self.binary),
                    expected_sha256=self.sha256,
                    runner=make_valid_runner(str(self.binary)),
                )
        finally:
            if prev is not None:
                os.environ[mod.TEAM_ID_ENV_VAR] = prev

    def test_missing_symlink_and_sha256_mismatch_fail_before_codesign(self):
        calls = 0

        def never_called(_args):
            nonlocal calls
            calls += 1
            return ok()

        with self.assertRaises(mod.SignatureError):
            mod.verify_binary(str(self.binary) + ".missing", runner=never_called, team_id=TEST_TEAM_ID)

        link = pathlib.Path(self.tmp.name) / "orbit-agent-link"
        os.symlink(self.binary, link)
        with self.assertRaises(mod.SignatureError):
            mod.verify_binary(str(link), runner=never_called, team_id=TEST_TEAM_ID)

        wrong_sha = hashlib.sha256(b"different").hexdigest()
        with self.assertRaises(mod.SignatureError):
            mod.verify_binary(str(self.binary), expected_sha256=wrong_sha, runner=never_called, team_id=TEST_TEAM_ID)

        with self.assertRaises(mod.SignatureError):
            mod.verify_binary(str(self.binary), expected_sha256="0" * 64, runner=never_called, team_id=TEST_TEAM_ID)

        self.assertEqual(calls, 0)

    def test_missing_and_tampered_fail_at_strict_verify_without_leaking_stderr(self):
        for label, code, raw_stderr in (
            ("missing", 1, "code object is not signed at all"),
            ("tampered", 1, "main executable failed strict validation"),
            ("adhoc", 3, "test-requirement: code failed to satisfy specified code requirement(s)"),
        ):
            calls = 0

            def failing(_args):
                nonlocal calls
                calls += 1
                return fail_out(code, raw_stderr)

            with self.assertRaises(mod.SignatureError) as ctx:
                mod.verify_binary(str(self.binary), runner=failing, team_id=TEST_TEAM_ID)
            self.assertEqual(calls, 1, label)
            self.assertNotIn(raw_stderr, str(ctx.exception), label)

    def test_adhoc_rejected(self):
        adhoc_details = (
            f"Executable={self.binary}\n"
            "Identifier=dev.hardimpact.orbit-agent\n"
            "CodeDirectory v=20400 size=420 flags=0x2(adhoc) hashes=7+2 location=embedded\n"
            "Signature=adhoc\n"
            "TeamIdentifier=not set\n"
        )
        with self.assertRaises(mod.SignatureError) as ctx:
            mod.verify_signature_details(adhoc_details, trusted_team_id=TEST_TEAM_ID)
        self.assertIn("ad-hoc", str(ctx.exception))

        adhoc_runtime = valid_details(self.binary).replace(
            "flags=0x10000(runtime)", "flags=0x10002(adhoc,runtime)"
        )
        with self.assertRaises(mod.SignatureError):
            mod.verify_signature_details(adhoc_runtime, trusted_team_id=TEST_TEAM_ID)

        with self.assertRaises(mod.SignatureError):
            mod.verify_designated_requirement(
                'designated => cdhash H"0123456789abcdef0123456789abcdef01234567"\n',
                EXPECTED_REQ,
            )

    def test_wrong_team_and_authority_chain_rejected(self):
        base = valid_details(self.binary)
        for mutated in (
            base.replace(TEST_TEAM_ID, "OTHER12345"),
            base.replace(
                f"Authority=Developer ID Application: Example Corp ({TEST_TEAM_ID})",
                "Authority=Developer ID Application: Other Org (OTHER12345)",
            ),
            base.replace(
                f"Authority=Developer ID Application: Example Corp ({TEST_TEAM_ID})",
                f"Authority=Apple Development: Example Corp ({TEST_TEAM_ID})",
            ),
            base.replace(
                f"Authority=Developer ID Application: Example Corp ({TEST_TEAM_ID})",
                f"Authority=Developer ID Application:   ({TEST_TEAM_ID})",
            ),
            base.replace(
                "Authority=Developer ID Certification Authority",
                "Authority=Apple Worldwide Developer Relations Certification Authority",
            ),
            base.replace("Authority=Apple Root CA", "Authority=Self Signed Root"),
        ):
            with self.assertRaises(mod.SignatureError):
                mod.verify_signature_details(mutated, trusted_team_id=TEST_TEAM_ID)

        wrong_team_req = "designated => " + EXPECTED_REQ.replace(
            TEST_TEAM_ID, "OTHER12345"
        )
        with self.assertRaises(mod.SignatureError):
            mod.verify_designated_requirement(wrong_team_req, EXPECTED_REQ)

    def test_wrong_identifier_and_drifted_requirement_rejected(self):
        base = valid_details(self.binary)
        with self.assertRaises(mod.SignatureError):
            mod.verify_signature_details(
                base.replace("Identifier=dev.hardimpact.orbit-agent", "Identifier=dev.hardimpact.other"),
                trusted_team_id=TEST_TEAM_ID,
            )
        with self.assertRaises(mod.SignatureError):
            mod.verify_signature_details(
                base + "Identifier=dev.hardimpact.orbit-agent\n",
                trusted_team_id=TEST_TEAM_ID,
            )

        wrong_id_req = "designated => " + EXPECTED_REQ.replace(
            "dev.hardimpact.orbit-agent", "orbit-agent"
        )
        with self.assertRaises(mod.SignatureError):
            mod.verify_designated_requirement(wrong_id_req, EXPECTED_REQ)

        broadened = (
            'designated => anchor apple generic and identifier "dev.hardimpact.orbit-agent" and '
            "(certificate leaf[field.1.2.840.113635.100.6.1.9] /* exists */ or "
            "certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and "
            "certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and "
            f"certificate leaf[subject.OU] = {TEST_TEAM_ID})"
        )
        with self.assertRaises(mod.SignatureError):
            mod.verify_designated_requirement(broadened, EXPECTED_REQ)

        with self.assertRaises(mod.SignatureError):
            mod.verify_designated_requirement(f"Executable={self.binary}\n", EXPECTED_REQ)

    def test_missing_runtime_or_timestamp_rejected(self):
        base = valid_details(self.binary)
        no_runtime = base.replace("flags=0x10000(runtime)", "flags=0x0(none)")
        with self.assertRaises(mod.SignatureError):
            mod.verify_signature_details(no_runtime, trusted_team_id=TEST_TEAM_ID)
        with self.assertRaises(mod.SignatureError):
            mod.verify_signature_details(
                no_runtime.replace(
                    f"Executable={self.binary}",
                    "Executable=/tmp/flags=0x10000(runtime)/orbit-agent",
                ),
                trusted_team_id=TEST_TEAM_ID,
            )
        with self.assertRaises(mod.SignatureError):
            mod.verify_signature_details(
                base.replace(
                    "Timestamp=Dec 15, 2026 at 12:00:00 PM",
                    "Signed Time=Dec 15, 2026 at 12:00:00 PM",
                ),
                trusted_team_id=TEST_TEAM_ID,
            )
        with self.assertRaises(mod.SignatureError):
            mod.verify_signature_details(
                base.replace("Timestamp=Dec 15, 2026 at 12:00:00 PM", "Timestamp=none"),
                trusted_team_id=TEST_TEAM_ID,
            )

    def test_extra_entitlements_and_malformed_plist_rejected(self):
        for payload in (
            '<plist version="1.0"><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>',
            '<plist version="1.0"><dict><key>com.apple.security.get-task-allow</key><true/></dict></plist>',
            "not xml",
            '<plist version="1.0"><dict/></plist>trailing',
            '<plist version="1.0"><array/></plist>',
        ):
            with self.assertRaises(mod.SignatureError):
                mod.verify_binary(
                    str(self.binary),
                    expected_sha256=self.sha256,
                    runner=make_valid_runner(str(self.binary), payload),
                    team_id=TEST_TEAM_ID,
                )


suite = unittest.defaultTestLoader.loadTestsFromTestCase(VerifyAgentSignatureTests)
result = unittest.TextTestRunner(verbosity=1).run(suite)
sys.exit(0 if result.wasSuccessful() else 1)
PY

echo "==> [2/3] Running offline integration tests for build-dmg.sh"

sha256_of() {
    python3 - "$1" <<'PY'
import hashlib, pathlib, sys
print(hashlib.sha256(pathlib.Path(sys.argv[1]).read_bytes()).hexdigest())
PY
}

setup_fixture() {
    local case_dir="$WORK/$1"
    mkdir -p "$case_dir/stubs" "$case_dir/managed" "$case_dir/out" "$case_dir/swift-bin/DesignKit_DesignKit.bundle"
    printf 'orbit-app-binary-stub\n' > "$case_dir/swift-bin/Orbit"
    chmod 0755 "$case_dir/swift-bin/Orbit"
    printf 'resource-stub\n' > "$case_dir/swift-bin/DesignKit_DesignKit.bundle/icon.svg"

    # Poison cargo on PATH: build-dmg.sh must NEVER compile orbit-agent.
    cat > "$case_dir/stubs/cargo" <<'STUB'
#!/usr/bin/env bash
echo "ERROR: build-dmg.sh must not invoke cargo ($*)" >&2
exit 99
STUB
    chmod +x "$case_dir/stubs/cargo"

    # Stub swift: logs calls and returns swift-bin path.
    cat > "$case_dir/stubs/swift" <<STUB
#!/usr/bin/env bash
set -euo pipefail
echo "\$*" >> "$case_dir/swift.log"
for arg in "\$@"; do
    if [[ "\$arg" == "--show-bin-path" ]]; then
        echo "$case_dir/swift-bin"
        exit 0
    fi
done
STUB
    chmod +x "$case_dir/stubs/swift"

    # Stub hdiutil: creates tar archives as .dmg and extracts/cleans them on attach/detach.
    cat > "$case_dir/stubs/hdiutil" <<STUB
#!/usr/bin/env bash
set -euo pipefail
echo "\$*" >> "$case_dir/hdiutil.log"
cmd="\$1"; shift
case "\$cmd" in
    create)
        src=""
        out=""
        while ((\$#)); do
            case "\$1" in
                -srcfolder) src="\$2"; shift 2 ;;
                -volname | -format) shift 2 ;;
                -ov) shift ;;
                *) out="\$1"; shift ;;
            esac
        done
        tar -cf "\$out" -C "\$src" .
        ;;
    attach)
        mnt=""
        dmg=""
        while ((\$#)); do
            case "\$1" in
                -mountpoint) mnt="\$2"; shift 2 ;;
                -readonly | -nobrowse | -noautoopen) shift ;;
                *) dmg="\$1"; shift ;;
            esac
        done
        mkdir -p "\$mnt"
        tar -xf "\$dmg" -C "\$mnt"
        if [[ "\${STUB_CORRUPT_DMG_AGENT:-0}" == "1" ]]; then
            printf 'tampered' >> "\$mnt/Orbit.app/Contents/MacOS/orbit-agent"
        fi
        ;;
    detach)
        mnt=""
        for arg in "\$@"; do
            case "\$arg" in
                -quiet | -force) ;;
                *) mnt="\$arg" ;;
            esac
        done
        if [[ -n "\$mnt" && -d "\$mnt" ]]; then
            rm -rf "\$mnt"
        fi
        ;;
    *)
        echo "unexpected hdiutil command: \$cmd" >&2
        exit 1
        ;;
esac
STUB
    chmod +x "$case_dir/stubs/hdiutil"

    # Stub codesign: simulates outer-app signing + Orbit Agent verification scenarios.
    cat > "$case_dir/stubs/codesign" <<STUB
#!/usr/bin/env bash
set -euo pipefail
echo "\$*" >> "$case_dir/codesign.log"
mode="\${STUB_CODESIGN_MODE:-valid}"
last=""
for arg in "\$@"; do last="\$arg"; done

# Outer Orbit.app ad-hoc signing.
if [[ "\$1" == "--force" ]]; then
    for arg in "\$@"; do
        if [[ "\$arg" == "--deep" ]]; then
            echo "ERROR: build-dmg.sh must never pass --deep to codesign" >&2
            exit 88
        fi
    done
    mkdir -p "\$last/Contents/_CodeSignature"
    printf 'adhoc-outer-seal\n' > "\$last/Contents/_CodeSignature/CodeResources"
    if [[ "\${STUB_MUTATE_AGENT_ON_SIGN:-0}" == "1" ]]; then
        printf 'mutated-by-codesign' >> "\$last/Contents/MacOS/orbit-agent"
    fi
    exit 0
fi

# Outer Orbit.app strict verify (2 args: --verify --strict <app>).
if [[ "\$#" -eq 3 && "\$1" == "--verify" && "\$2" == "--strict" ]]; then
    [[ -f "\$3/Contents/_CodeSignature/CodeResources" ]] || { echo "outer app not signed" >&2; exit 1; }
    exit 0
fi

# Orbit Agent verification calls.
if [[ "\$1" == "--verify" ]]; then
    case "\$mode" in
        missing_sig) echo "code object is not signed at all" >&2; exit 1 ;;
        verify_fail) echo "test-requirement: code failed to satisfy specified code requirement(s)" >&2; exit 3 ;;
        *) echo "valid on disk" >&2; exit 0 ;;
    esac
fi

if [[ "\$1" == "-dvv" ]]; then
    case "\$mode" in
        adhoc)
            cat >&2 <<EOF
Executable=\$last
Identifier=dev.hardimpact.orbit-agent
CodeDirectory v=20400 size=420 flags=0x2(adhoc) hashes=7+2 location=embedded
Signature=adhoc
TeamIdentifier=not set
EOF
            exit 0
            ;;
        wrong_team)
            team="OTHER12345"
            id="dev.hardimpact.orbit-agent"
            flags="flags=0x10000(runtime)"
            ts="Timestamp=Dec 15, 2026 at 12:00:00 PM"
            ;;
        wrong_id)
            team="TEAMID1234"
            id="dev.hardimpact.other-agent"
            flags="flags=0x10000(runtime)"
            ts="Timestamp=Dec 15, 2026 at 12:00:00 PM"
            ;;
        no_runtime)
            team="TEAMID1234"
            id="dev.hardimpact.orbit-agent"
            flags="flags=0x0(none)"
            ts="Timestamp=Dec 15, 2026 at 12:00:00 PM"
            ;;
        no_timestamp)
            team="TEAMID1234"
            id="dev.hardimpact.orbit-agent"
            flags="flags=0x10000(runtime)"
            ts="Signed Time=Dec 15, 2026 at 12:00:00 PM"
            ;;
        *)
            team="TEAMID1234"
            id="dev.hardimpact.orbit-agent"
            flags="flags=0x10000(runtime)"
            ts="Timestamp=Dec 15, 2026 at 12:00:00 PM"
            ;;
    esac
    cat >&2 <<EOF
Executable=\$last
Identifier=\$id
Format=Mach-O thin (arm64)
CodeDirectory v=20500 size=4096 \$flags hashes=120+2 location=embedded
Signature size=9028
Authority=Developer ID Application: Example Corp (\$team)
Authority=Developer ID Certification Authority
Authority=Apple Root CA
\$ts
Info.plist=not bound
TeamIdentifier=\$team
EOF
    exit 0
fi

if [[ "\$1" == "-d" && "\$2" == "-r-" ]]; then
    echo "Executable=\$last" >&2
    if [[ "\$mode" == "wrong_req" ]]; then
        echo 'designated => anchor apple generic and identifier "dev.hardimpact.orbit-agent" and certificate leaf[subject.OU] = OTHER12345'
    elif [[ "\$mode" == "broad_req" ]]; then
        echo 'designated => anchor apple generic and identifier "dev.hardimpact.orbit-agent" and (certificate leaf[field.1.2.840.113635.100.6.1.9] /* exists */ or certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = TEAMID1234)'
    else
        echo 'designated => anchor apple generic and identifier "dev.hardimpact.orbit-agent" and certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = TEAMID1234'
    fi
    exit 0
fi

if [[ "\$1" == "-d" && "\$2" == "--entitlements" ]]; then
    echo "Executable=\$last" >&2
    if [[ "\$mode" == "extra_entitlements" ]]; then
        echo '<plist version="1.0"><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>'
    fi
    exit 0
fi

echo "unexpected codesign args: \$*" >&2
exit 1
STUB
    chmod +x "$case_dir/stubs/codesign"
}

run_dmg() {
    local case_dir="$1"; shift
    PATH="$case_dir/stubs:$PATH" \
    ORBIT_APPLE_TEAM_ID="TEAMID1234" \
    ORBIT_DMG_CODESIGN_BIN="$case_dir/stubs/codesign" \
    ORBIT_DMG_HDIUTIL_BIN="$case_dir/stubs/hdiutil" \
    ORBIT_DMG_SWIFT_BIN="$case_dir/stubs/swift" \
        "$BUILD_DMG" "$@"
}

COMMIT="452314306c8ee64305d683a95f52904ee77ab163"

# Case 1: Positive managed release build preserves exact bytes, avoids --deep, verifies DMG.
setup_fixture positive-managed
c1="$WORK/positive-managed"
mkdir -p "$c1/managed/$COMMIT/bin"
printf '\xcf\xfa\xed\xfevalid-signed-agent-bytes-v1\n' > "$c1/managed/$COMMIT/bin/orbit-agent"
chmod 0755 "$c1/managed/$COMMIT/bin/orbit-agent"
printf '%s\n' "$COMMIT" > "$c1/managed/$COMMIT/.orbit-version"
c1_sha="$(sha256_of "$c1/managed/$COMMIT/bin/orbit-agent")"

if ! run_dmg "$c1" --agent-release "$COMMIT" --managed-root "$c1/managed" --agent-sha256 "$c1_sha" --out-dir "$c1/out" >"$c1/stdout.log" 2>"$c1/stderr.log"; then
    fail "positive-managed failed unexpectedly: $(cat "$c1/stderr.log")"
else
    cmp -s "$c1/managed/$COMMIT/bin/orbit-agent" "$c1/out/Orbit.app/Contents/MacOS/orbit-agent" \
        || fail "positive-managed: bundled orbit-agent bytes differ from signed input"
    [[ -f "$c1/out/Orbit.dmg" ]] || fail "positive-managed: Orbit.dmg missing"
    [[ -x "$c1/out/Orbit.app/Contents/MacOS/Orbit" ]] || fail "positive-managed: Orbit executable missing or not executable"
    [[ -f "$c1/out/Orbit.app/Contents/Info.plist" ]] || fail "positive-managed: Info.plist missing"
    [[ ! -L "$c1/out/Orbit.app/Contents/Resources/Orbit.icns" && -s "$c1/out/Orbit.app/Contents/Resources/Orbit.icns" ]] \
        || fail "positive-managed: Contents/Resources/Orbit.icns missing or empty"
    python3 - "$c1/out/Orbit.app/Contents/Info.plist" <<'PY' || fail "positive-managed: invalid Orbit bundle metadata"
import plistlib, sys
with open(sys.argv[1], "rb") as f:
    info = plistlib.load(f)
for key, expected in (
    ("CFBundleExecutable", "Orbit"),
    ("CFBundleIconFile", "Orbit"),
    ("CFBundleIdentifier", "dev.hardimpact.orbit"),
):
    if info.get(key) != expected:
        sys.exit(f"{key} expected {expected!r}, got {info.get(key)!r}")
PY
    [[ -f "$c1/out/Orbit.app/Contents/Library/LaunchDaemons/dev.hardimpact.orbit-agent.plist" ]] \
        || fail "positive-managed: LaunchDaemon plist missing"
    [[ -f "$c1/out/Orbit.app/Contents/Resources/DesignKit_DesignKit.bundle/icon.svg" ]] \
        || fail "positive-managed: SwiftPM resource bundle missing"
    if grep -q -- "--deep" "$c1/codesign.log"; then
        fail "positive-managed: codesign was called with --deep"
    fi
    verify_count="$(grep -c -- "--test-requirement" "$c1/codesign.log" || true)"
    [[ "$verify_count" -eq 3 ]] || fail "positive-managed: expected 3 strict Orbit Agent verifications (pre, post-sign, mounted DMG), got $verify_count"
    grep -q -- "^attach -readonly -nobrowse -noautoopen -mountpoint " "$c1/hdiutil.log" \
        || fail "positive-managed: finished DMG was not mounted read-only for verification"
    grep -q -- "^detach -quiet " "$c1/hdiutil.log" \
        || fail "positive-managed: finished DMG was not detached"
fi

# Case 2: Positive explicit --signed-agent file works identically.
setup_fixture positive-file
c2="$WORK/positive-file"
printf '\xcf\xfa\xed\xfevalid-signed-agent-file\n' > "$c2/signed-orbit-agent"
chmod 0755 "$c2/signed-orbit-agent"
c2_sha="$(sha256_of "$c2/signed-orbit-agent")"

if ! run_dmg "$c2" --signed-agent "$c2/signed-orbit-agent" --agent-sha256 "$c2_sha" --out-dir "$c2/out" >"$c2/stdout.log" 2>"$c2/stderr.log"; then
    fail "positive-file failed unexpectedly: $(cat "$c2/stderr.log")"
else
    cmp -s "$c2/signed-orbit-agent" "$c2/out/Orbit.app/Contents/MacOS/orbit-agent" \
        || fail "positive-file: bundled orbit-agent bytes differ from signed input"
fi

# Case 3: Missing/invalid CLI inputs, reserved release names, symlinks, and SHA-256 mismatches fail closed.
setup_fixture bad-inputs
c3="$WORK/bad-inputs"
mkdir -p "$c3/managed/$COMMIT/bin"
printf 'signed-bytes\n' > "$c3/managed/$COMMIT/bin/orbit-agent"
c3_sha="$(sha256_of "$c3/managed/$COMMIT/bin/orbit-agent")"
wrong_sha="$(python3 -c 'import hashlib; print(hashlib.sha256(b"other").hexdigest())')"

for label in no-args missing-sha reserved-current reserved-live wrong-sha both-inputs missing-file; do
    set +e
    case "$label" in
        no-args) run_dmg "$c3" --out-dir "$c3/out" >/dev/null 2>&1 ;;
        missing-sha) run_dmg "$c3" --agent-release "$COMMIT" --managed-root "$c3/managed" --out-dir "$c3/out" >/dev/null 2>&1 ;;
        reserved-current) run_dmg "$c3" --agent-release current --managed-root "$c3/managed" --agent-sha256 "$c3_sha" --out-dir "$c3/out" >/dev/null 2>&1 ;;
        reserved-live) run_dmg "$c3" --agent-release live --managed-root "$c3/managed" --agent-sha256 "$c3_sha" --out-dir "$c3/out" >/dev/null 2>&1 ;;
        wrong-sha) run_dmg "$c3" --agent-release "$COMMIT" --managed-root "$c3/managed" --agent-sha256 "$wrong_sha" --out-dir "$c3/out" >/dev/null 2>&1 ;;
        both-inputs) run_dmg "$c3" --agent-release "$COMMIT" --signed-agent "$c3/managed/$COMMIT/bin/orbit-agent" --agent-sha256 "$c3_sha" --out-dir "$c3/out" >/dev/null 2>&1 ;;
        missing-file) run_dmg "$c3" --signed-agent "$c3/does-not-exist" --agent-sha256 "$c3_sha" --out-dir "$c3/out" >/dev/null 2>&1 ;;
    esac
    rc=$?
    set -e
    if [[ "$rc" -eq 0 ]]; then
        fail "bad-inputs/$label unexpectedly succeeded"
    fi
done

# Symlinked agent binary and mismatched .orbit-version marker fail closed.
ln -s "$c3/managed/$COMMIT/bin/orbit-agent" "$c3/symlink-agent"
if run_dmg "$c3" --signed-agent "$c3/symlink-agent" --agent-sha256 "$c3_sha" --out-dir "$c3/out" >/dev/null 2>&1; then
    fail "bad-inputs/symlink-agent unexpectedly succeeded"
fi
printf '0000000000000000000000000000000000000000\n' > "$c3/managed/$COMMIT/.orbit-version"
if run_dmg "$c3" --agent-release "$COMMIT" --managed-root "$c3/managed" --agent-sha256 "$c3_sha" --out-dir "$c3/out" >/dev/null 2>&1; then
    fail "bad-inputs/mismatched-orbit-version unexpectedly succeeded"
fi
if [[ -e "$c3/swift.log" ]]; then
    fail "bad-inputs: swift build ran even though Orbit Agent input validation failed"
fi

# Case 4: Signature policy failures refuse packaging before swift build runs.
for mode in missing_sig verify_fail adhoc wrong_team wrong_id wrong_req broad_req no_runtime no_timestamp extra_entitlements; do
    setup_fixture "sig-$mode"
    cd_case="$WORK/sig-$mode"
    printf 'fixture-binary-%s\n' "$mode" > "$cd_case/agent"
    sha="$(sha256_of "$cd_case/agent")"
    if STUB_CODESIGN_MODE="$mode" run_dmg "$cd_case" --signed-agent "$cd_case/agent" --agent-sha256 "$sha" --out-dir "$cd_case/out" >/dev/null 2>&1; then
        fail "sig-$mode: build-dmg.sh unexpectedly succeeded"
    fi
    if [[ -e "$cd_case/swift.log" ]]; then
        fail "sig-$mode: swift build ran despite pre-packaging signature refusal"
    fi
    if [[ -e "$cd_case/out/Orbit.dmg" || -e "$cd_case/out/Orbit.app" ]]; then
        fail "sig-$mode: refused run left artifacts in out-dir"
    fi
done

# Case 5: Post-outer-signing mutation fails closed and preserves existing out-dir untouched.
setup_fixture post-sign-mutation
c5="$WORK/post-sign-mutation"
printf 'signed-agent-v5\n' > "$c5/agent"
c5_sha="$(sha256_of "$c5/agent")"
printf 'previous-good-dmg\n' > "$c5/out/Orbit.dmg"
if STUB_MUTATE_AGENT_ON_SIGN=1 run_dmg "$c5" --signed-agent "$c5/agent" --agent-sha256 "$c5_sha" --out-dir "$c5/out" >/dev/null 2>&1; then
    fail "post-sign-mutation: build-dmg.sh unexpectedly succeeded after outer codesign mutated orbit-agent"
fi
[[ "$(cat "$c5/out/Orbit.dmg")" == "previous-good-dmg" ]] \
    || fail "post-sign-mutation: failed run clobbered existing Orbit.dmg"

# Case 6: Corrupted finished DMG fails closed, detaches mount, and leaves out-dir untouched.
setup_fixture dmg-corruption
c6="$WORK/dmg-corruption"
printf 'signed-agent-v6\n' > "$c6/agent"
c6_sha="$(sha256_of "$c6/agent")"
printf 'previous-good-dmg\n' > "$c6/out/Orbit.dmg"
if STUB_CORRUPT_DMG_AGENT=1 run_dmg "$c6" --signed-agent "$c6/agent" --agent-sha256 "$c6_sha" --out-dir "$c6/out" >/dev/null 2>&1; then
    fail "dmg-corruption: build-dmg.sh unexpectedly succeeded with corrupted DMG agent"
fi
grep -q -- "^detach -quiet " "$c6/hdiutil.log" \
    || fail "dmg-corruption: cleanup trap did not detach mounted DMG"
[[ "$(cat "$c6/out/Orbit.dmg")" == "previous-good-dmg" ]] \
    || fail "dmg-corruption: failed run clobbered existing Orbit.dmg"

echo "==> [3/3] Native macOS /usr/bin/codesign checks"
if [[ "$(uname -s)" == "Darwin" ]]; then
    native="$WORK/native"
    mkdir -p "$native"

    # Missing file fails closed.
    if python3 "$VERIFY_SCRIPT" --team-id TEAMID1234 "$native/missing" >/dev/null 2>&1; then
        fail "native: missing file unexpectedly passed"
    fi

    # Symlink fails closed.
    ln -s /usr/bin/true "$native/link-true"
    if python3 "$VERIFY_SCRIPT" --team-id TEAMID1234 "$native/link-true" >/dev/null 2>&1; then
        fail "native: symlink unexpectedly passed"
    fi

    # Real Apple system binary fails closed (wrong identifier/team).
    if python3 "$VERIFY_SCRIPT" --team-id TEAMID1234 /usr/bin/true >/dev/null 2>&1; then
        fail "native: /usr/bin/true unexpectedly passed"
    fi

    # Unsigned Mach-O fails closed.
    cp /usr/bin/true "$native/unsigned-agent"
    /usr/bin/codesign --remove-signature "$native/unsigned-agent" >/dev/null 2>&1
    if python3 "$VERIFY_SCRIPT" --team-id TEAMID1234 "$native/unsigned-agent" >/dev/null 2>&1; then
        fail "native: unsigned binary unexpectedly passed"
    fi

    # Ad-hoc signed Mach-O carrying dev.hardimpact.orbit-agent still fails closed.
    cp /usr/bin/true "$native/adhoc-agent"
    /usr/bin/codesign --force --sign - --identifier dev.hardimpact.orbit-agent "$native/adhoc-agent" >/dev/null 2>&1
    if python3 "$VERIFY_SCRIPT" --team-id TEAMID1234 "$native/adhoc-agent" >/dev/null 2>&1; then
        fail "native: ad-hoc signed binary unexpectedly passed"
    fi
else
    echo "    (skipped native /usr/bin/codesign subtests on $(uname -s); runs natively on macOS in CI)"
fi

if [[ "$FAILURES" -ne 0 ]]; then
    echo "test-build-dmg: $FAILURES failure(s)" >&2
    exit 1
fi
echo "test-build-dmg: all checks passed"
