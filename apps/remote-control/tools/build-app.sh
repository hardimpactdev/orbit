#!/bin/bash
# Builds Remote Control.app, ad-hoc signed:
#
#   Remote Control.app/Contents/
#   ├── Info.plist         com.nckrtl.remote-control, LSUIElement (no Dock icon)
#   ├── MacOS/remote-control                 the Rust service (src/)
#   ├── Resources/com.nckrtl.remote-control.plist   its LaunchAgent template
#   └── Helpers/Remote Control Helper.app     the capture and input helper (macos/), bundle id
#       com.nckrtl.conn-screen, so the Screen Recording and Accessibility grants it holds stay valid
#
# Usage: apps/remote-control/tools/build-app.sh --adhoc [--test-frame] [--out <dir>]
#   --adhoc       sign ad hoc (codesign -s -). Release signing is "Remote Control 8"; until then
#                 this is the only mode.
#   --test-frame  after the build, run the offline frame check (examples/frame_check.rs) against
#                 the bundled service: a fake helper sends one frame and a viewer holding a token
#                 must receive it.
#   --out <dir>   where the bundle goes (default: apps/remote-control/target/bundle).
#
# Cargo runs offline and locked, with CARGO_INCREMENTAL=0, unless the caller sets these otherwise.
# Prints the bundle path last.
set -euo pipefail

NAME="Remote Control"
BUNDLE_ID="com.nckrtl.remote-control"
HELPER_NAME="Remote Control Helper"
HELPER_BUNDLE_ID="com.nckrtl.conn-screen"
here="$(cd "$(dirname "$0")/.." && pwd)"

fail() { echo "build-app: $*" >&2; exit 1; }
adhoc=0 test_frame=0 out="$here/target/bundle"
while (($#)); do
  case "$1" in
    --adhoc) adhoc=1; shift ;;
    --test-frame) test_frame=1; shift ;;
    --out) out="${2:?}"; shift 2 ;;
    *) fail "unknown argument $1" ;;
  esac
done
((adhoc)) || fail "only --adhoc signing is supported yet (release signing is Remote Control 8)"
[[ "$(uname -s)" == Darwin ]] || fail "builds on macOS only"
command -v swift >/dev/null || fail "needs swift (Xcode or the Command Line Tools)"
command -v cargo >/dev/null || fail "needs cargo"
export CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}" CARGO_NET_OFFLINE="${CARGO_NET_OFFLINE:-true}"
manifest="$here/Cargo.toml"
version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$manifest" | head -1)"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "unexpected crate version $version"

work="$(mktemp -d)"
cleanup() { chmod -R u+w "$work" 2>/dev/null || true; rm -rf "$work"; }
trap cleanup EXIT

echo "build-app: building the service" >&2
cargo build --release --locked --manifest-path "$manifest" --bin remote-control >&2
target="$(cargo metadata --format-version 1 --no-deps --locked --manifest-path "$manifest" \
  | /usr/bin/python3 -I -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
service_bin="$target/release/remote-control"
[[ -x "$service_bin" ]] || fail "cargo made no $service_bin"

echo "build-app: building the helper" >&2
helper_build=(swift build -c release --arch arm64 --package-path "$here/macos" --scratch-path "$work/swift-build")
"${helper_build[@]}" >&2 || fail "swift build of the helper failed"
helper_bin="$("${helper_build[@]}" --show-bin-path)/ConnScreen"
[[ -x "$helper_bin" ]] || fail "swift build made no ConnScreen binary at $helper_bin"

app="$work/$NAME.app"
helper="$app/Contents/Helpers/$HELPER_NAME.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$helper/Contents/MacOS" "$helper/Contents/Resources"
ditto "$service_bin" "$app/Contents/MacOS/remote-control"
ditto "$here/resources/$BUNDLE_ID.plist" "$app/Contents/Resources/$BUNDLE_ID.plist"
ditto "$helper_bin" "$helper/Contents/MacOS/ConnScreen"
ditto "$here/macos/Resources/$HELPER_BUNDLE_ID.plist" "$helper/Contents/Resources/$HELPER_BUNDLE_ID.plist"
sed -e "s|__VERSION__|$version|g" -e "s|__BUILD__|$version|g" \
  "$here/macos/Resources/Info.plist" > "$helper/Contents/Info.plist"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleDisplayName</key><string>$NAME</string>
  <key>CFBundleExecutable</key><string>remote-control</string>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>$NAME</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>15.0</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>
PLIST
for plist in "$app/Contents/Info.plist" "$helper/Contents/Info.plist" \
  "$app/Contents/Resources/$BUNDLE_ID.plist" "$helper/Contents/Resources/$HELPER_BUNDLE_ID.plist"; do
  plutil -lint "$plist" >/dev/null || fail "invalid plist $plist"
done
[[ "$(plutil -extract CFBundleIdentifier raw "$helper/Contents/Info.plist")" == "$HELPER_BUNDLE_ID" ]] \
  || fail "the helper's bundle id is not $HELPER_BUNDLE_ID"

# Inside out: the nested helper first, so the outer signature seals its signed bundle.
codesign --force --sign - "$helper"
codesign --force --sign - "$app"
codesign --verify --deep --strict "$app" || fail "the signature does not verify"
for pair in "$helper:$HELPER_BUNDLE_ID" "$app:$BUNDLE_ID"; do
  id="$(codesign -dv "${pair%:*}" 2>&1 | sed -n 's/^Identifier=//p')"
  [[ "$id" == "${pair##*:}" ]] || fail "signed identifier of ${pair%:*} is $id, not ${pair##*:}"
done

mkdir -p "$out"
rm -rf "${out:?}/$NAME.app"
ditto "$app" "$out/$NAME.app"
bundle="$out/$NAME.app"
"$bundle/Contents/MacOS/remote-control" --version >&2

if ((test_frame)); then
  echo "build-app: frame check against the bundle" >&2
  cargo build --release --locked --manifest-path "$manifest" --example frame_check >&2
  "$target/release/examples/frame_check" "$bundle/Contents/MacOS/remote-control" >&2 \
    || fail "the frame check failed"
fi
echo "$bundle"
