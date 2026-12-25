#!/bin/bash
# Builds Orbit Remote Control.app with its nested Orbit Remote Control Helper.app.
# Usage: apps/remote-control/tools/build-app.sh (--adhoc | --unsigned) [--test-frame] [--out <dir>]
#   --adhoc       sign and verify both bundles locally.
#   --unsigned    strip linker signatures for later Developer ID signing.
#   --test-frame  after the build, run the offline frame check (examples/frame_check.rs) against
#                 the bundled service: a fake helper sends one frame and a viewer holding a token
#                 must receive it.
#   --out <dir>   where the bundle goes (default: apps/remote-control/target/bundle).
#
# Cargo runs offline and locked, with CARGO_INCREMENTAL=0, unless the caller sets these otherwise.
# Both Info.plists carry the checkout's HEAD as `OrbitSourceCommit`, and the service is built with
# it as ORBIT_SOURCE_COMMIT: the service and the helper log it when they start, so their logs can
# be matched to a build. Prints the bundle path last.
set -euo pipefail

NAME="Orbit Remote Control"
BUNDLE_ID="dev.hardimpact.orbit.remote-control"
HELPER_NAME="$NAME Helper"
HELPER_BUNDLE_ID="$BUNDLE_ID.helper"
SERVICE_EXE="orbit-remote-control"
HELPER_EXE="$SERVICE_EXE-helper"
here="$(cd "$(dirname "$0")/.." && pwd)"

fail() { echo "build-app: $*" >&2; exit 1; }
mode="" test_frame=0 out="$here/target/bundle"
while (($#)); do
  case "$1" in
    --adhoc|--unsigned)
      [[ -z "$mode" ]] || fail "choose exactly one of --adhoc or --unsigned"
      mode="$1"; shift ;;
    --test-frame) test_frame=1; shift ;;
    --out)
      [[ -n "${2:-}" && "$2" != --* ]] || fail "--out needs a directory"
      out="$2"; shift 2 ;;
    *) fail "unknown argument $1" ;;
  esac
done
[[ -n "$mode" ]] || fail "choose --adhoc or --unsigned"
[[ "$mode" == --adhoc || "$test_frame" == 0 ]] || fail "--test-frame requires --adhoc"
export MACOSX_DEPLOYMENT_TARGET=27.0
[[ "$(uname -s)" == Darwin ]] || fail "builds on macOS only"
command -v swift >/dev/null || fail "needs swift (Xcode or the Command Line Tools)"
command -v cargo >/dev/null || fail "needs cargo"
export CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}" CARGO_NET_OFFLINE="${CARGO_NET_OFFLINE:-true}"
manifest="$here/Cargo.toml"
version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$manifest" | head -1)"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "unexpected crate version $version"
commit="$(git -C "$here" rev-parse HEAD 2>/dev/null)" || fail "builds from a git checkout (for OrbitSourceCommit)"
[[ "$commit" =~ ^[0-9a-f]{40}$ ]] || fail "unexpected commit $commit"
export ORBIT_SOURCE_COMMIT="$commit"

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
helper_bin="$("${helper_build[@]}" --show-bin-path)/OrbitRemoteControlHelper"
[[ -x "$helper_bin" ]] || fail "swift build made no OrbitRemoteControlHelper binary at $helper_bin"

app="$work/$NAME.app"
helper="$app/Contents/Helpers/$HELPER_NAME.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$helper/Contents/MacOS" "$helper/Contents/Resources"
ditto "$service_bin" "$app/Contents/MacOS/$SERVICE_EXE"
ditto "$here/resources/$BUNDLE_ID.plist" "$app/Contents/Resources/$BUNDLE_ID.plist"
ditto "$helper_bin" "$helper/Contents/MacOS/$HELPER_EXE"
ditto "$here/macos/Resources/$HELPER_BUNDLE_ID.plist" "$helper/Contents/Resources/$HELPER_BUNDLE_ID.plist"
sed -e "s|__VERSION__|$version|g" -e "s|__BUILD__|$version|g" -e "s|__COMMIT__|$commit|g" \
  "$here/macos/Resources/Info.plist" > "$helper/Contents/Info.plist"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleDisplayName</key><string>$NAME</string>
  <key>CFBundleExecutable</key><string>$SERVICE_EXE</string>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>$NAME</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>$MACOSX_DEPLOYMENT_TARGET</string>
  <key>LSUIElement</key><true/>
  <key>OrbitSourceCommit</key><string>$commit</string>
</dict>
</plist>
PLIST
prepare_bundle() {
  local bundle="$1" id="$2" exe="$3"
  local info="$bundle/Contents/Info.plist" agent="$bundle/Contents/Resources/$id.plist"
  local bin="$bundle/Contents/MacOS/$exe"
  plutil -lint "$info" "$agent" >/dev/null || fail "invalid plist in $bundle"
  [[ "$(plutil -extract CFBundleIdentifier raw "$info")" == "$id" &&
     "$(plutil -extract Label raw "$agent")" == "$id" &&
     "$(plutil -extract AssociatedBundleIdentifiers.0 raw "$agent")" == "$id" ]] \
    || fail "expected bundle and LaunchAgent identity $id"
  [[ "$(plutil -extract CFBundleExecutable raw "$info")" == "$exe" && -x "$bin" ]] \
    || fail "expected executable $bin"
  [[ "$(plutil -extract OrbitSourceCommit raw "$info")" == "$commit" ]] \
    || fail "expected OrbitSourceCommit $commit in $info"
  if [[ "$mode" == --adhoc ]]; then
    codesign --force --sign - "$bundle"
    codesign --verify --deep --strict "$bundle"
    codesign -dv "$bundle" 2>&1 | grep -Fx "Identifier=$id" >&2 \
      || fail "wrong signed identifier for $bundle"
  else
    # Apple Silicon linkers can ad-hoc sign even a release build.
    if codesign -d "$bin" 2>/dev/null; then
      codesign --remove-signature "$bin"
    fi
    if codesign -d "$bin" 2>/dev/null; then
      fail "signature remains on $bin"
    fi
  fi
}

# Sign inside out so the outer signature seals the signed helper.
prepare_bundle "$helper" "$HELPER_BUNDLE_ID" "$HELPER_EXE"
prepare_bundle "$app" "$BUNDLE_ID" "$SERVICE_EXE"

mkdir -p "$out"
rm -rf "${out:?}/$NAME.app"
ditto "$app" "$out/$NAME.app"
bundle="$out/$NAME.app"
if [[ "$mode" == --adhoc ]]; then
  "$bundle/Contents/MacOS/$SERVICE_EXE" --version >&2
fi

if ((test_frame)); then
  echo "build-app: frame check against the bundle" >&2
  cargo build --release --locked --manifest-path "$manifest" --example frame_check >&2
  "$target/release/examples/frame_check" "$bundle/Contents/MacOS/$SERVICE_EXE" >&2 \
    || fail "the frame check failed"
fi
echo "$bundle"
