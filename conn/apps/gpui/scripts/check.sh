#!/usr/bin/env bash
set -euo pipefail

GPUI_ONLY=0
for arg in "$@"; do
  case "$arg" in
    --gpui-only) GPUI_ONLY=1 ;;
    *)
      echo "usage: $0 [--gpui-only]" >&2
      exit 2
      ;;
  esac
done

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "==> cargo fmt --all -- --check"
cargo fmt --all -- --check

echo "==> cargo clippy --locked --workspace --all-targets -- -D warnings"
cargo clippy --locked --workspace --all-targets -- -D warnings

if [ "${CONN_GPUI_SERIAL_TESTS:-0}" = "1" ]; then
  echo "==> cargo test --locked --workspace"
  cargo test --locked --workspace
else
  echo "==> python3 -I scripts/run-tests-parallel.py"
  python3 -I "$ROOT/scripts/run-tests-parallel.py"
fi

# Drives the annotation overlay in headless Chrome; the tests skip themselves when Chrome is missing.
# CI's macOS job (--gpui-only) leaves them to the required Ubuntu run in conn-checks.yml.
echo "==> annotation overlay browser tests"
if [ "$GPUI_ONLY" -eq 1 ]; then
  echo "skipped: required on Ubuntu (conn-checks.yml, run-overlay-browser-tests.sh)"
elif command -v node >/dev/null 2>&1; then
  node --test crates/conn-panel-browser/src/browser_annotation_overlay.test.mjs
else
  echo "skipped: node is not installed"
fi

if [ "$GPUI_ONLY" -eq 0 ]; then
  # The shared GPUI-free core (conn-client, conn-state, conn-theme, conn-orbit, conn-ffi) is its own
  # workspace at the repo root.
  cd "$ROOT/../.."
  echo "==> shared crates: cargo fmt --all -- --check"
  cargo fmt --all -- --check
  echo "==> shared crates: cargo clippy --locked --workspace --all-targets -- -D warnings"
  cargo clippy --locked --workspace --all-targets -- -D warnings
  echo "==> shared crates: cargo test --locked --workspace"
  cargo test --locked --workspace
fi

echo "==> all checks passed"
