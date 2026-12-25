#!/usr/bin/env bash
# Packages Orbit.app, ad-hoc signed, and Orbit.dmg for local use. The app contains no Orbit Agent:
# the agent is installed and updated on its own under `/opt/orbit-agent`. Releases sign the bundle
# from `bundle-unsigned.sh` instead.
#
# Usage:
#   apps/macos/scripts/build-dmg.sh [--out-dir <dir>]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
APP_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

CODESIGN_BIN="${ORBIT_DMG_CODESIGN_BIN:-/usr/bin/codesign}"
HDIUTIL_BIN="${ORBIT_DMG_HDIUTIL_BIN:-/usr/bin/hdiutil}"
SWIFT_BIN="${ORBIT_DMG_SWIFT_BIN:-swift}"

die() {
    echo "build-dmg: $*" >&2
    exit 1
}

usage() {
    cat >&2 <<'USAGE'
usage:
  apps/macos/scripts/build-dmg.sh [--out-dir <dir>]

options:
  --out-dir <dir>  Output directory for Orbit.app and Orbit.dmg (default: apps/macos/dist)
  -h, --help       Show this help text
USAGE
}

OUT_DIR="$APP_DIR/dist"

while (($#)); do
    case "$1" in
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

ICON_SOURCE="$APP_DIR/Resources/Orbit.icns"
[[ ! -L "$ICON_SOURCE" && -f "$ICON_SOURCE" && -s "$ICON_SOURCE" ]] || die "missing app icon at $ICON_SOURCE"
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

echo "==> Building Orbit (release)"
"$SWIFT_BIN" build --package-path "$APP_DIR" -c release
BIN_DIR="$("$SWIFT_BIN" build --package-path "$APP_DIR" -c release --show-bin-path)"
[[ -f "$BIN_DIR/Orbit" ]] || die "built Orbit executable missing at $BIN_DIR/Orbit"

STAGE_DMG_SRC="$WORK_DIR/dmg-src"
STAGE_APP="$STAGE_DMG_SRC/Orbit.app"
STAGE_DMG="$WORK_DIR/Orbit.dmg"

echo "==> Assembling Orbit.app bundle"
mkdir -p "$STAGE_APP/Contents/MacOS" "$STAGE_APP/Contents/Resources"
cp "$BIN_DIR/Orbit" "$STAGE_APP/Contents/MacOS/Orbit"
cp "$ICON_SOURCE" "$STAGE_APP/Contents/Resources/Orbit.icns"

# Copy SwiftPM resource bundles (e.g. DesignKit SuperHeroicons) into Contents/Resources.
for bundle in "$BIN_DIR"/*.bundle; do
    if [[ -d "$bundle" ]]; then
        cp -R "$bundle" "$STAGE_APP/Contents/Resources/"
    fi
done

cat > "$STAGE_APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>dev.hardimpact.orbit</string>
    <key>CFBundleName</key>
    <string>Orbit</string>
    <key>CFBundleExecutable</key>
    <string>Orbit</string>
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
PLIST

echo "==> Ad-hoc signing Orbit.app"
"$CODESIGN_BIN" --force --sign - "$STAGE_APP"
"$CODESIGN_BIN" --verify --strict "$STAGE_APP"

echo "==> Creating Orbit.dmg"
"$HDIUTIL_BIN" create -volname "Orbit" -srcfolder "$STAGE_DMG_SRC" -ov -format UDZO "$STAGE_DMG"

echo "==> Verifying finished Orbit.dmg contents"
mkdir -p "$MOUNT_DIR"
"$HDIUTIL_BIN" attach -readonly -nobrowse -noautoopen -mountpoint "$MOUNT_DIR" "$STAGE_DMG" >/dev/null
DMG_MOUNTED=1

DMG_APP="$MOUNT_DIR/Orbit.app"
[[ ! -L "$DMG_APP" && -d "$DMG_APP" ]] || die "finished DMG does not contain Orbit.app at volume root"
"$CODESIGN_BIN" --verify --strict "$DMG_APP"

"$HDIUTIL_BIN" detach -quiet "$MOUNT_DIR"
DMG_MOUNTED=0

APP_BUNDLE="$OUT_DIR/Orbit.app"
DMG_PATH="$OUT_DIR/Orbit.dmg"
mkdir -p "$OUT_DIR"
rm -rf "$APP_BUNDLE" "$DMG_PATH"
mv "$STAGE_APP" "$APP_BUNDLE"
mv "$STAGE_DMG" "$DMG_PATH"

echo "Done: $DMG_PATH"
