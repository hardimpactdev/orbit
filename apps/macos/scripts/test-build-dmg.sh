#!/usr/bin/env bash
# Offline tests for `build-dmg.sh`, with stubbed swift, codesign and hdiutil, on Linux and macOS.
# Called by `apps/macos/scripts/test-ipc.sh` in CI (`macos-ipc.yml`).
set -euo pipefail

SCRIPTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BUILD_DMG="$SCRIPTS_DIR/build-dmg.sh"

command -v python3 >/dev/null 2>&1 || { echo "test-build-dmg: python3 is required" >&2; exit 1; }

WORK="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/orbit-build-dmg-tests.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

FAILURES=0
fail() {
    echo "FAIL: $*" >&2
    FAILURES=$((FAILURES + 1))
}

setup_fixture() {
    local case_dir="$WORK/$1"
    mkdir -p "$case_dir/stubs" "$case_dir/out" "$case_dir/swift-bin/DesignKit_DesignKit.bundle"
    printf 'orbit-app-binary-stub\n' > "$case_dir/swift-bin/Orbit"
    chmod 0755 "$case_dir/swift-bin/Orbit"
    printf 'resource-stub\n' > "$case_dir/swift-bin/DesignKit_DesignKit.bundle/icon.svg"

    # Poison cargo on PATH: build-dmg.sh must never compile orbit-agent.
    cat > "$case_dir/stubs/cargo" <<'STUB'
#!/usr/bin/env bash
echo "ERROR: build-dmg.sh must not invoke cargo ($*)" >&2
exit 99
STUB

    # Stub swift: logs calls and returns the swift-bin path.
    cat > "$case_dir/stubs/swift" <<STUB
#!/usr/bin/env bash
set -euo pipefail
echo "\$*" >> "$case_dir/swift.log"
for arg in "\$@"; do
    if [[ "\$arg" == "--show-bin-path" ]]; then
        echo "$case_dir/swift-bin"
    fi
done
STUB

    # Stub hdiutil: a tar archive stands in for the .dmg.
    cat > "$case_dir/stubs/hdiutil" <<STUB
#!/usr/bin/env bash
set -euo pipefail
echo "\$*" >> "$case_dir/hdiutil.log"
cmd="\$1"; shift
case "\$cmd" in
    create)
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
        while ((\$#)); do
            case "\$1" in
                -mountpoint) mnt="\$2"; shift 2 ;;
                -readonly | -nobrowse | -noautoopen) shift ;;
                *) dmg="\$1"; shift ;;
            esac
        done
        tar -xf "\$dmg" -C "\$mnt"
        if [[ "\${STUB_CORRUPT_DMG:-0}" == "1" ]]; then
            rm "\$mnt/Orbit.app/Contents/_CodeSignature/CodeResources"
        fi
        ;;
    detach)
        for arg in "\$@"; do mnt="\$arg"; done
        rm -rf "\$mnt"
        ;;
    *)
        echo "unexpected hdiutil command: \$cmd" >&2
        exit 1
        ;;
esac
STUB

    # Stub codesign: seals the app and verifies the seal is present.
    cat > "$case_dir/stubs/codesign" <<STUB
#!/usr/bin/env bash
set -euo pipefail
echo "\$*" >> "$case_dir/codesign.log"
for arg in "\$@"; do app="\$arg"; done
case "\$1" in
    --force)
        mkdir -p "\$app/Contents/_CodeSignature"
        printf 'adhoc-seal\n' > "\$app/Contents/_CodeSignature/CodeResources"
        ;;
    --verify) [[ -f "\$app/Contents/_CodeSignature/CodeResources" ]] ;;
    *) echo "unexpected codesign args: \$*" >&2; exit 1 ;;
esac
STUB
    chmod +x "$case_dir/stubs/"*
}

run_dmg() {
    local case_dir="$1"; shift
    PATH="$case_dir/stubs:$PATH" \
    ORBIT_DMG_CODESIGN_BIN="$case_dir/stubs/codesign" \
    ORBIT_DMG_HDIUTIL_BIN="$case_dir/stubs/hdiutil" \
    ORBIT_DMG_SWIFT_BIN="$case_dir/stubs/swift" \
        "$BUILD_DMG" "$@"
}

# Case 1: the packaged app is helper-free, and the finished DMG is mounted and verified.
setup_fixture positive
c1="$WORK/positive"
if ! run_dmg "$c1" --out-dir "$c1/out" >"$c1/stdout.log" 2>"$c1/stderr.log"; then
    fail "positive failed unexpectedly: $(cat "$c1/stderr.log")"
else
    app="$c1/out/Orbit.app/Contents"
    [[ -f "$c1/out/Orbit.dmg" ]] || fail "positive: Orbit.dmg missing"
    [[ "$(ls -A "$app/MacOS")" == "Orbit" && -x "$app/MacOS/Orbit" ]] \
        || fail "positive: Contents/MacOS must hold only the Orbit executable"
    [[ ! -e "$app/Library" ]] || fail "positive: Orbit.app must not embed a LaunchDaemon"
    [[ -s "$app/Resources/Orbit.icns" ]] || fail "positive: Orbit.icns missing or empty"
    [[ -f "$app/Resources/DesignKit_DesignKit.bundle/icon.svg" ]] \
        || fail "positive: SwiftPM resource bundle missing"
    python3 - "$app/Info.plist" <<'PY' || fail "positive: invalid Orbit bundle metadata"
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
    [[ "$(grep -c -- "^--verify --strict " "$c1/codesign.log")" -eq 2 ]] \
        || fail "positive: expected the staged and the mounted app to be verified"
    grep -q -- "^attach -readonly -nobrowse -noautoopen -mountpoint " "$c1/hdiutil.log" \
        || fail "positive: finished DMG was not mounted read-only for verification"
    grep -q -- "^detach -quiet " "$c1/hdiutil.log" || fail "positive: finished DMG was not detached"
fi

# Case 2: the retired embedded-agent options are refused before anything is built.
setup_fixture retired-options
c2="$WORK/retired-options"
for option in --agent-release --signed-agent --agent-sha256 --managed-root --team-id; do
    if run_dmg "$c2" "$option" value --out-dir "$c2/out" >/dev/null 2>&1; then
        fail "retired-options: $option unexpectedly accepted"
    fi
done
[[ ! -e "$c2/swift.log" ]] || fail "retired-options: swift build ran for a refused option"

# Case 3: a corrupted DMG fails closed, detaches, and leaves the previous output untouched.
setup_fixture dmg-corruption
c3="$WORK/dmg-corruption"
printf 'previous-good-dmg\n' > "$c3/out/Orbit.dmg"
if STUB_CORRUPT_DMG=1 run_dmg "$c3" --out-dir "$c3/out" >/dev/null 2>&1; then
    fail "dmg-corruption: build-dmg.sh unexpectedly succeeded with a corrupted DMG"
fi
grep -q -- "^detach -quiet " "$c3/hdiutil.log" || fail "dmg-corruption: mounted DMG was not detached"
[[ "$(cat "$c3/out/Orbit.dmg")" == "previous-good-dmg" ]] \
    || fail "dmg-corruption: failed run clobbered existing Orbit.dmg"

if [[ "$FAILURES" -ne 0 ]]; then
    echo "test-build-dmg: $FAILURES failure(s)" >&2
    exit 1
fi
echo "test-build-dmg: all checks passed"
