#!/usr/bin/env bash
# Packages Orbit.app and Orbit.dmg reusing an existing Developer ID signed Darwin Technician
# (`orbit-agent`) binary rather than compiling an ad-hoc agent or recursively re-signing.
#
# Usage:
#   apps/macos/scripts/build-dmg.sh \
#     --agent-release <40-hex-commit> \
#     --agent-sha256 <64-hex-executable-sha256> \
#     [--managed-root <dir>] [--out-dir <dir>]
#
#   apps/macos/scripts/build-dmg.sh \
#     --signed-agent <path-to-signed-orbit-agent> \
#     --agent-sha256 <64-hex-executable-sha256> \
#     [--out-dir <dir>]
#
# The expected executable SHA-256 comes from the verified Technician signing receipt
# (`BinarySignReceipt.binary_sha256`). On a managed Mac, immutable versioned Technician
# binaries live at `/opt/orbit-agent/<commit>/bin/orbit-agent`.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
APP_DIR="$ROOT/apps/macos"
VERIFY_SCRIPT="$SCRIPT_DIR/verify-agent-signature.py"

CODESIGN_BIN="${ORBIT_DMG_CODESIGN_BIN:-/usr/bin/codesign}"
HDIUTIL_BIN="${ORBIT_DMG_HDIUTIL_BIN:-/usr/bin/hdiutil}"
SWIFT_BIN="${ORBIT_DMG_SWIFT_BIN:-swift}"
PYTHON_BIN="${ORBIT_DMG_PYTHON_BIN:-python3}"

die() {
    echo "build-dmg: $*" >&2
    exit 1
}

usage() {
    cat >&2 <<'USAGE'
usage:
  apps/macos/scripts/build-dmg.sh --agent-release <40-hex-commit> --agent-sha256 <64-hex-sha256> [--managed-root <dir>] [--out-dir <dir>]
  apps/macos/scripts/build-dmg.sh --signed-agent <path> --agent-sha256 <64-hex-sha256> [--out-dir <dir>]

options:
  --agent-release <sha>   40-char lowercase hex commit SHA of an immutable signed Technician
                          installed under <managed-root>/<sha>/bin/orbit-agent
  --managed-root <dir>    Root directory for managed Technician releases (default: /opt/orbit-agent)
  --signed-agent <path>   Explicit regular file path to an existing Developer ID signed orbit-agent
  --agent-sha256 <sha256> Required 64-char lowercase hex SHA-256 of the signed orbit-agent executable
                          (BinarySignReceipt.binary_sha256)
  --team-id <team_id>     10-char Apple Developer Team ID (or set ORBIT_APPLE_TEAM_ID)
  --out-dir <dir>         Output directory for Orbit.app and Orbit.dmg (default: apps/macos/dist)
  -h, --help              Show this help text
USAGE
}

AGENT_RELEASE=""
MANAGED_ROOT=""
SIGNED_AGENT=""
AGENT_SHA256=""
TEAM_ID="${ORBIT_APPLE_TEAM_ID:-}"
OUT_DIR="$APP_DIR/dist"

while (($#)); do
    case "$1" in
        --agent-release)
            [[ $# -ge 2 && -n "${2:-}" ]] || die "--agent-release requires a 40-character lowercase hex commit SHA"
            AGENT_RELEASE="$2"
            shift 2
            ;;
        --managed-root)
            [[ $# -ge 2 && -n "${2:-}" ]] || die "--managed-root requires a directory path"
            MANAGED_ROOT="$2"
            shift 2
            ;;
        --signed-agent)
            [[ $# -ge 2 && -n "${2:-}" ]] || die "--signed-agent requires a file path"
            SIGNED_AGENT="$2"
            shift 2
            ;;
        --agent-sha256)
            [[ $# -ge 2 && -n "${2:-}" ]] || die "--agent-sha256 requires a 64-character lowercase hex SHA-256"
            AGENT_SHA256="$2"
            shift 2
            ;;
        --team-id)
            [[ $# -ge 2 && -n "${2:-}" ]] || die "--team-id requires a 10-character Apple Developer Team ID"
            TEAM_ID="$2"
            shift 2
            ;;
        --out-dir)
            [[ $# -ge 2 && -n "${2:-}" ]] || die "--out-dir requires a directory path"
            OUT_DIR="$2"
            shift 2
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            usage
            die "unknown argument '$1'"
            ;;
    esac
done

COMMIT_PATTERN='^[0-9a-f]{40}$'
SHA256_PATTERN='^[0-9a-f]{64}$'

if [[ -n "$AGENT_RELEASE" && -n "$SIGNED_AGENT" ]]; then
    die "specify either --agent-release or --signed-agent, not both"
fi
if [[ -z "$AGENT_RELEASE" && -z "$SIGNED_AGENT" ]]; then
    usage
    die "an existing signed Technician input is required (--agent-release or --signed-agent)"
fi
if [[ -z "$AGENT_SHA256" ]]; then
    usage
    die "--agent-sha256 is required (expected executable SHA-256 from BinarySignReceipt.binary_sha256)"
fi
[[ "$AGENT_SHA256" =~ $SHA256_PATTERN ]] || die "--agent-sha256 must be 64 lowercase hexadecimal characters"
if [[ "${AGENT_SHA256//${AGENT_SHA256:0:1}/}" == "" ]]; then
    die "--agent-sha256 must not be a uniform placeholder digest"
fi

if [[ -n "$AGENT_RELEASE" ]]; then
    [[ "$AGENT_RELEASE" =~ $COMMIT_PATTERN ]] || die "--agent-release must be a 40-character lowercase hex commit SHA (not 'current' or 'live')"
    MANAGED_ROOT="${MANAGED_ROOT:-/opt/orbit-agent}"
    MANAGED_ROOT="${MANAGED_ROOT%/}"
    [[ ! -L "$MANAGED_ROOT" && -d "$MANAGED_ROOT" ]] || die "managed agent root missing or symlinked: $MANAGED_ROOT"

    RELEASE_DIR="$MANAGED_ROOT/$AGENT_RELEASE"
    [[ ! -L "$RELEASE_DIR" && -d "$RELEASE_DIR" ]] || die "immutable Technician release directory missing or symlinked: $RELEASE_DIR"
    [[ ! -L "$RELEASE_DIR/bin" && -d "$RELEASE_DIR/bin" ]] || die "Technician bin directory missing or symlinked: $RELEASE_DIR/bin"

    if [[ -e "$RELEASE_DIR/.orbit-version" || -L "$RELEASE_DIR/.orbit-version" ]]; then
        [[ ! -L "$RELEASE_DIR/.orbit-version" && -f "$RELEASE_DIR/.orbit-version" ]] \
            || die "Technician version marker is invalid or symlinked: $RELEASE_DIR/.orbit-version"
        MARKER_VERSION="$(tr -d '[:space:]' < "$RELEASE_DIR/.orbit-version")"
        [[ "$MARKER_VERSION" == "$AGENT_RELEASE" ]] \
            || die "Technician version marker ($MARKER_VERSION) does not match --agent-release ($AGENT_RELEASE)"
    fi

    AGENT_SOURCE="$RELEASE_DIR/bin/orbit-agent"
else
    if [[ -n "$MANAGED_ROOT" ]]; then
        die "--managed-root cannot be combined with --signed-agent"
    fi
    AGENT_SOURCE="$SIGNED_AGENT"
fi

[[ ! -L "$AGENT_SOURCE" && -f "$AGENT_SOURCE" ]] || die "signed orbit-agent binary missing or not a regular file: $AGENT_SOURCE"
ICON_SOURCE="$APP_DIR/Resources/Orbit.icns"
[[ ! -L "$ICON_SOURCE" && -f "$ICON_SOURCE" && -s "$ICON_SOURCE" ]] || die "missing app icon at $ICON_SOURCE"
[[ -f "$VERIFY_SCRIPT" ]] || die "missing signature verifier: $VERIFY_SCRIPT"
[[ "$CODESIGN_BIN" == /* && -x "$CODESIGN_BIN" ]] || die "codesign executable unavailable at $CODESIGN_BIN"
[[ "$HDIUTIL_BIN" == /* && -x "$HDIUTIL_BIN" ]] || die "hdiutil executable unavailable at $HDIUTIL_BIN"

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/orbit-dmg.XXXXXX")"
chmod 0700 "$WORK_DIR"
MOUNT_DIR="$WORK_DIR/mnt"
DMG_MOUNTED=0

cleanup() {
    if [[ "$DMG_MOUNTED" == "1" ]]; then
        "$HDIUTIL_BIN" detach -quiet "$MOUNT_DIR" 2>/dev/null \
            || "$HDIUTIL_BIN" detach -force -quiet "$MOUNT_DIR" 2>/dev/null \
            || true
    fi
    rm -rf "$WORK_DIR"
}
trap cleanup EXIT

STAGED_AGENT="$WORK_DIR/orbit-agent"
cp "$AGENT_SOURCE" "$STAGED_AGENT"
chmod 0755 "$STAGED_AGENT"

echo "==> Verifying signed Technician input (pre-packaging)"
VERIFY_TEAM_ARGS=()
if [[ -n "$TEAM_ID" ]]; then
    VERIFY_TEAM_ARGS=(--team-id "$TEAM_ID")
fi
"$PYTHON_BIN" "$VERIFY_SCRIPT" \
    "${VERIFY_TEAM_ARGS[@]}" \
    --expected-sha256 "$AGENT_SHA256" \
    --codesign "$CODESIGN_BIN" \
    "$STAGED_AGENT"

echo "==> Building OrbitApp (release)"
"$SWIFT_BIN" build --package-path "$APP_DIR" -c release
BIN_DIR="$("$SWIFT_BIN" build --package-path "$APP_DIR" -c release --show-bin-path)"
[[ -f "$BIN_DIR/OrbitApp" ]] || die "built OrbitApp executable missing at $BIN_DIR/OrbitApp"

STAGE_DMG_SRC="$WORK_DIR/dmg-src"
STAGE_APP="$STAGE_DMG_SRC/Orbit.app"
STAGE_DMG="$WORK_DIR/Orbit.dmg"

echo "==> Assembling Orbit.app bundle"
mkdir -p "$STAGE_APP/Contents/MacOS" \
         "$STAGE_APP/Contents/Resources" \
         "$STAGE_APP/Contents/Library/LaunchDaemons"

cp "$BIN_DIR/OrbitApp" "$STAGE_APP/Contents/MacOS/OrbitApp"
cp -p "$STAGED_AGENT" "$STAGE_APP/Contents/MacOS/orbit-agent"
cp "$ICON_SOURCE" "$STAGE_APP/Contents/Resources/Orbit.icns"
cp "$APP_DIR/Resources/dev.hardimpact.orbit-agent.plist" \
   "$STAGE_APP/Contents/Library/LaunchDaemons/dev.hardimpact.orbit-agent.plist"

# Copy SwiftPM resource bundles (e.g. DesignKit SuperHeroicons) into Contents/Resources.
for bundle in "$BIN_DIR"/*.bundle; do
    if [[ -d "$bundle" ]]; then
        cp -R "$bundle" "$STAGE_APP/Contents/Resources/"
    fi
done

cat > "$STAGE_APP/Contents/Info.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>dev.hardimpact.orbit</string>
    <key>CFBundleName</key>
    <string>Orbit</string>
    <key>CFBundleExecutable</key>
    <string>OrbitApp</string>
    <key>CFBundleIconFile</key>
    <string>Orbit</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSUIElement</key>
    <true/>
    <key>LSMultipleInstancesProhibited</key>
    <true/>
</dict>
</plist>
EOF

echo "==> Ad-hoc signing outer Orbit.app (no --deep; preserving Developer ID orbit-agent)"
"$CODESIGN_BIN" --force --sign - "$STAGE_APP"
"$CODESIGN_BIN" --verify --strict "$STAGE_APP"

echo "==> Verifying bundled Technician inside Orbit.app (post-signing)"
BUNDLED_AGENT="$STAGE_APP/Contents/MacOS/orbit-agent"
[[ ! -L "$BUNDLED_AGENT" && -f "$BUNDLED_AGENT" ]] || die "bundled orbit-agent missing or symlinked after outer-app signing"
cmp -s "$STAGED_AGENT" "$BUNDLED_AGENT" || die "bundled orbit-agent bytes changed during packaging or outer-app signing"
"$PYTHON_BIN" "$VERIFY_SCRIPT" \
    "${VERIFY_TEAM_ARGS[@]}" \
    --expected-sha256 "$AGENT_SHA256" \
    --codesign "$CODESIGN_BIN" \
    "$BUNDLED_AGENT"

echo "==> Creating Orbit.dmg"
"$HDIUTIL_BIN" create -volname "Orbit" -srcfolder "$STAGE_DMG_SRC" -ov -format UDZO "$STAGE_DMG"

echo "==> Verifying finished Orbit.dmg contents"
mkdir -p "$MOUNT_DIR"
"$HDIUTIL_BIN" attach -readonly -nobrowse -noautoopen -mountpoint "$MOUNT_DIR" "$STAGE_DMG" >/dev/null
DMG_MOUNTED=1

DMG_APP="$MOUNT_DIR/Orbit.app"
DMG_AGENT="$DMG_APP/Contents/MacOS/orbit-agent"
[[ ! -L "$DMG_APP" && -d "$DMG_APP" ]] || die "finished DMG does not contain Orbit.app at volume root"
[[ ! -L "$DMG_AGENT" && -f "$DMG_AGENT" ]] || die "finished DMG is missing regular Contents/MacOS/orbit-agent"
cmp -s "$STAGED_AGENT" "$DMG_AGENT" || die "finished DMG orbit-agent bytes differ from verified signed input"
"$PYTHON_BIN" "$VERIFY_SCRIPT" \
    "${VERIFY_TEAM_ARGS[@]}" \
    --expected-sha256 "$AGENT_SHA256" \
    --codesign "$CODESIGN_BIN" \
    "$DMG_AGENT"
"$CODESIGN_BIN" --verify --strict "$DMG_APP"

"$HDIUTIL_BIN" detach -quiet "$MOUNT_DIR"
DMG_MOUNTED=0

APP_BUNDLE="$OUT_DIR/Orbit.app"
DMG_PATH="$OUT_DIR/Orbit.dmg"
mkdir -p "$OUT_DIR"
rm -rf "$APP_BUNDLE" "$DMG_PATH"
mv "$STAGE_APP" "$APP_BUNDLE"
mv "$STAGE_DMG" "$DMG_PATH"

echo "Done: $DMG_PATH (verified Developer ID orbit-agent sha256=$AGENT_SHA256)"
