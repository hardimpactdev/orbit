#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
APP_DIR="$ROOT/apps/macos"
OUT_DIR="$APP_DIR/dist"
APP_BUNDLE="$OUT_DIR/Orbit.app"
DMG_PATH="$OUT_DIR/Orbit.dmg"

echo "==> Building orbit-agent (release)"
cargo build --manifest-path "$ROOT/Cargo.toml" --release -p orbit-agent

echo "==> Building OrbitApp (release)"
swift build --package-path "$APP_DIR" -c release

BIN_DIR="$(swift build --package-path "$APP_DIR" -c release --show-bin-path)"

echo "==> Assembling Orbit.app bundle"
rm -rf "$APP_BUNDLE" "$DMG_PATH"
mkdir -p "$APP_BUNDLE/Contents/MacOS" \
         "$APP_BUNDLE/Contents/Resources" \
         "$APP_BUNDLE/Contents/Library/LaunchDaemons"

cp "$BIN_DIR/OrbitApp" "$APP_BUNDLE/Contents/MacOS/OrbitApp"
cp "$ROOT/target/release/orbit-agent" "$APP_BUNDLE/Contents/MacOS/orbit-agent"
cp "$APP_DIR/Resources/dev.hardimpact.orbit-agent.plist" \
   "$APP_BUNDLE/Contents/Library/LaunchDaemons/dev.hardimpact.orbit-agent.plist"

# Copy SwiftPM resource bundles (e.g. DesignKit SuperHeroicons) into Contents/Resources.
for bundle in "$BIN_DIR"/*.bundle; do
    if [ -d "$bundle" ]; then
        cp -R "$bundle" "$APP_BUNDLE/Contents/Resources/"
    fi
done

cat > "$APP_BUNDLE/Contents/Info.plist" <<'EOF'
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

echo "==> Ad-hoc signing Orbit.app"
codesign --force --deep --sign - "$APP_BUNDLE"

echo "==> Creating Orbit.dmg"
hdiutil create -volname "Orbit" -srcfolder "$APP_BUNDLE" -ov -format UDZO "$DMG_PATH"
echo "Done: $DMG_PATH"
