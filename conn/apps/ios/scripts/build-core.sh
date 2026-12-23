#!/usr/bin/env bash
# Builds conn-ffi for iOS device + simulator and packages ConnCore.xcframework for Swift/Xcode.
# Intended to run on a Mac with Xcode + iOS SDK installed (e.g. nick-vm).
set -euo pipefail

IOS_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REPO_ROOT="$(cd "$IOS_ROOT/../.." && pwd)"
GENERATED_DIR="$IOS_ROOT/ConnCore/Generated"
OUT_XCFRAMEWORK="$IOS_ROOT/build/ConnCore.xcframework"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"

IOS_TARGETS=(
  "aarch64-apple-ios"
  "aarch64-apple-ios-sim"
)

if ! command -v rustup >/dev/null 2>&1; then
  echo "rustup is required to install iOS Rust targets" >&2
  exit 1
fi
if ! command -v xcodebuild >/dev/null 2>&1; then
  echo "xcodebuild is required to package ConnCore.xcframework" >&2
  exit 1
fi

if [[ ! -f "$GENERATED_DIR/conn_ffiFFI.h" || ! -f "$GENERATED_DIR/conn_ffiFFI.modulemap" ]]; then
  echo "Missing generated headers in $GENERATED_DIR; run apps/ios/scripts/ios-bindings.sh first" >&2
  exit 1
fi

# Build the C parts (ring) for the app's deployment target, not the SDK's version.
# Otherwise the linker warns that the objects were built for a newer iOS than the app.
DEPLOYMENT_TARGET="$(sed -n 's/^ *iOS: "\([0-9.]*\)"$/\1/p' "$IOS_ROOT/project.yml" | head -1)"
if [[ -z "$DEPLOYMENT_TARGET" ]]; then
  echo "Could not read the iOS deploymentTarget from $IOS_ROOT/project.yml" >&2
  exit 1
fi
export IPHONEOS_DEPLOYMENT_TARGET="$DEPLOYMENT_TARGET"

# conn-ffi is a member of Conn's shared workspace (conn/), which pins the toolchain.
cd "$REPO_ROOT"
TOOLCHAIN_BIN="$(dirname "$(rustup which cargo)")"
export PATH="$TOOLCHAIN_BIN:$PATH"

installed_targets="$(rustup target list --installed)"
for target in "${IOS_TARGETS[@]}"; do
  if ! grep -qx "$target" <<<"$installed_targets"; then
    echo "==> Installing Rust target $target"
    rustup target add "$target"
  fi
done

echo "==> Building conn-ffi (release) for ${IOS_TARGETS[*]}"
target_args=()
for target in "${IOS_TARGETS[@]}"; do
  target_args+=(--target "$target")
done
CARGO_TARGET_DIR="$TARGET_DIR" cargo build --locked --release -p conn-ffi --lib "${target_args[@]}"

DEVICE_LIB="$TARGET_DIR/aarch64-apple-ios/release/libconn_ffi.a"
SIM_LIB="$TARGET_DIR/aarch64-apple-ios-sim/release/libconn_ffi.a"
for lib in "$DEVICE_LIB" "$SIM_LIB"; do
  if [[ ! -f "$lib" ]]; then
    echo "Expected static library missing at $lib" >&2
    exit 1
  fi
done

# Overlapping checks can finish Cargo together. Give each xcodebuild a private
# destination on the same filesystem as the published framework.
mkdir -p "$IOS_ROOT/build"
STAGE="$(mktemp -d "$IOS_ROOT/build/.conn-core.XXXXXX")"
trap 'rm -rf "$STAGE"' EXIT
STAGE_HEADERS="$STAGE/Headers"
mkdir "$STAGE_HEADERS"
cp "$GENERATED_DIR/conn_ffiFFI.h" "$STAGE_HEADERS/"
cp "$GENERATED_DIR/conn_ffiFFI.modulemap" "$STAGE_HEADERS/module.modulemap"

echo "==> Packaging $OUT_XCFRAMEWORK"
xcodebuild -create-xcframework \
  -library "$DEVICE_LIB" -headers "$STAGE_HEADERS" \
  -library "$SIM_LIB" -headers "$STAGE_HEADERS" \
  -output "$STAGE/ConnCore.xcframework"

# Only replace the previous framework after packaging succeeds. Serialize the
# two moves so a concurrent publisher cannot nest one framework inside another.
(
  /usr/bin/lockf 9
  if [[ -e "$OUT_XCFRAMEWORK" || -L "$OUT_XCFRAMEWORK" ]]; then
    mv "$OUT_XCFRAMEWORK" "$STAGE/previous"
  fi
  mv "$STAGE/ConnCore.xcframework" "$OUT_XCFRAMEWORK"
) 9>"$OUT_XCFRAMEWORK.lock"

echo "==> Built $OUT_XCFRAMEWORK"
