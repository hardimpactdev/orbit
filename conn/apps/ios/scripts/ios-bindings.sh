#!/usr/bin/env bash
# Generates Swift bindings (Swift source, C header, modulemap) from the host conn-ffi library
# into apps/ios/ConnCore/Generated/.
#
#   apps/ios/scripts/ios-bindings.sh           # regenerate Generated/
#   apps/ios/scripts/ios-bindings.sh --check   # generate into a temporary folder and fail if
#                                              # Generated/ differs (CI runs this on Linux)
#
# The bindings are written unformatted (`--no-format`), so the output is the same on every host
# whether or not swift-format is installed.
set -euo pipefail

mode="write"
case "${1:-}" in
  "") ;;
  --check) mode=check ;;
  *) echo "usage: $0 [--check]" >&2; exit 2 ;;
esac

IOS_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CONN_ROOT="$(cd "$IOS_ROOT/../.." && pwd)"
GENERATED="$IOS_ROOT/ConnCore/Generated"
TARGET_DIR="${CARGO_TARGET_DIR:-$CONN_ROOT/target}"

# conn-ffi is a member of Conn's shared workspace (conn/), which pins the toolchain.
cd "$CONN_ROOT"

echo "==> Building host conn-ffi cdylib"
CARGO_TARGET_DIR="$TARGET_DIR" cargo build --locked -p conn-ffi --lib

case "$(uname -s)" in
  Darwin) LIB_EXT="dylib" ;;
  Linux)  LIB_EXT="so" ;;
  *)
    echo "Unsupported host OS: $(uname -s)" >&2
    exit 1
    ;;
esac

LIB_PATH="$TARGET_DIR/debug/libconn_ffi.$LIB_EXT"
if [[ ! -f "$LIB_PATH" ]]; then
  echo "Expected compiled library not found at $LIB_PATH" >&2
  exit 1
fi

if [[ "$mode" == check ]]; then
  OUT_DIR="$(mktemp -d "${TMPDIR:-/tmp}/conn-ffi-bindings.XXXXXX")"
  trap 'rm -rf "$OUT_DIR"' EXIT
else
  OUT_DIR="$GENERATED"
  mkdir -p "$OUT_DIR"
  rm -f "$OUT_DIR"/*.swift "$OUT_DIR"/*.h "$OUT_DIR"/*.modulemap
fi

echo "==> Generating Swift bindings into $OUT_DIR"
CARGO_TARGET_DIR="$TARGET_DIR" cargo run --locked -p conn-ffi --features bindgen --bin uniffi-bindgen -- \
  generate \
  --library "$LIB_PATH" \
  --language swift \
  --no-format \
  --out-dir "$OUT_DIR"

if [[ "$mode" == check ]]; then
  # Every generated file must match, and Generated/ must hold nothing else.
  if ! diff -r -u "$GENERATED" "$OUT_DIR"; then
    echo "apps/ios/ConnCore/Generated is stale: run apps/ios/scripts/ios-bindings.sh and commit the result" >&2
    exit 1
  fi
  echo "==> apps/ios/ConnCore/Generated matches conn-ffi"
else
  echo "==> Generated files:"
  ls -la "$OUT_DIR"
fi
