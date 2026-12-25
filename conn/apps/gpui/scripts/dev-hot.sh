#!/usr/bin/env bash
# Live Rust hot-patching dev loop via GPUI's built-in Subsecond integration + Dioxus CLI (`dx`).
#
# Edits inside `crates/conn-app` (render bodies, layout, copy, styling, handlers) compile and
# hot-patch directly into the running macOS app window in ~2-3s while keeping the PID, window
# position, WebSocket connection, active thread, and open right-panel tabs alive.
#
# Caveats (Subsecond 0.7.10):
# - Only the executable tip crate (`crates/conn-app`) hot-patches live; edits in workspace library
#   crates (`conn-theme`, `conn-state`, `conn-client`, `conn-desktop`, `conn-web`) or struct layout
#   changes require a full rebuild (press `r` inside `dx serve`).
# - `hot-reload` is gated on `debug_assertions` inside `gpui-pre/build.rs` and never enters release.
# - Uses `$HOME/.cargo/bin/dx` explicitly so Homebrew's Deno `dx` (`/opt/homebrew/bin/dx`) does not
#   shadow Dioxus CLI.
#
# Usage:
#   scripts/dev-hot.sh                                  # live mode: the saved Orbit target, Hub-confirmed
#   scripts/dev-hot.sh --sandbox                        # isolated disposable :3891 dev server + automation
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEV="${CONN_GPUI_DEV:-/tmp/conn-gpui-dev}"
PORT="${CONN_GPUI_PORT:-3891}"
DX_BIN="${DX_BIN:-$HOME/.cargo/bin/dx}"
DX_PORT="${CONN_GPUI_DX_PORT:-18743}"

SANDBOX=0
for arg in "$@"; do
  case "$arg" in
    --sandbox) SANDBOX=1 ;;
    --live) SANDBOX=0 ;;
    *)
      echo "usage: $0 [--live|--sandbox]" >&2
      exit 2
      ;;
  esac
done

if [[ "$SANDBOX" == "1" ]]; then
  # An installed Conn may run beside the sandbox. With its drafts the app would yield to it; with its
  # browser profile it would replace its host and close its pages; with its control state directory
  # it would take over its control socket.
  export CONN_GPUI_CONFIG_DIR="${CONN_GPUI_CONFIG_DIR:-$DEV/config}"
  export CONN_GPUI_CEF_DIR="${CONN_GPUI_CEF_DIR:-$DEV/cef}"
  export CONN_GPUI_CONTROL_STATE_DIR="${CONN_GPUI_CONTROL_STATE_DIR:-$DEV/state}"
fi

# One CEF host per browser profile, shared by every Commander on it. A persistent
# `conn-cef-host` holding the profile is expected: the app dx starts attaches to it (or replaces
# it when it is another build). Another Conn app holding the profile itself (an older build with
# Chromium inside) would leave the app dx starts with no browser and no agent tabs, so that still
# stops here. conn-web writes the holder's process id into this lock file. Development builds use
# the development profile (`profile-dev`), never the release app's `profile`.
CEF_PROFILE="${CONN_GPUI_CEF_PROFILE_DIR:-${CONN_GPUI_CEF_DIR:-$HOME/Library/Application Support/conn-gpui/cef}/profile-dev}"
PROFILE_PID="$(head -c 32 "$CEF_PROFILE/conn-app.lock" 2>/dev/null || true)"
if [[ "$PROFILE_PID" =~ ^[0-9]+$ ]] && kill -0 "$PROFILE_PID" 2>/dev/null \
  && lsof -t "$CEF_PROFILE/conn-app.lock" 2>/dev/null | grep -qx "$PROFILE_PID"; then
  PROFILE_HOLDER="$(ps -o comm= -p "$PROFILE_PID" 2>/dev/null || true)"
  if [[ "$(basename -- "$PROFILE_HOLDER")" != "conn-cef-host" ]]; then
    echo "error: Conn process $PROFILE_PID ($PROFILE_HOLDER) holds the browser profile at $CEF_PROFILE." >&2
    echo "Quit it first (kill $PROFILE_PID), or set CONN_GPUI_CEF_PROFILE_DIR to another profile." >&2
    exit 1
  fi
  echo "note: CEF host $PROFILE_PID holds the browser profile; the app attaches to it or replaces it." >&2
fi

if [[ ! -x "$DX_BIN" ]] || ! "$DX_BIN" --version 2>/dev/null | grep -qi "dioxus"; then
  echo "error: Dioxus CLI (dx 0.7.10) not found at $DX_BIN" >&2
  echo "Install with:" >&2
  echo "  curl -fsSL https://github.com/DioxusLabs/dioxus/releases/download/v0.7.10/dx-aarch64-apple-darwin.tar.gz | tar -xz -C /tmp && install -m 755 /tmp/dx \"$DX_BIN\"" >&2
  exit 1
fi

FEATURES="hot-reload"
if [[ "$SANDBOX" == "1" ]]; then
  "$ROOT/scripts/dev-server.sh" start >/dev/null
  BIN_SERVER="$ROOT/target-conn-server/release/conn-server"
  if [[ ! -s "$DEV/bearer" ]]; then
    "$BIN_SERVER" auth session issue --state-dir "$DEV/state" --token-only --label conn-gpui \
      > "$DEV/bearer"
  fi
  export CONN_GPUI_AUTOMATION="${CONN_GPUI_AUTOMATION:-$DEV/automation-port}"
  # The app has no direct-connect env var. Once dx has started the app, connect its window
  # to the dev server through the automation hook (waits up to 10 minutes for the first build).
  rm -f "$CONN_GPUI_AUTOMATION"
  CONN_DEV_CONNECT_WAIT=6000 "$ROOT/scripts/connect-dev-server.sh" "$CONN_GPUI_AUTOMATION" \
    "http://127.0.0.1:$PORT" "$DEV/bearer" &
  export CONN_GPUI_ORBIT_SYNC="${CONN_GPUI_ORBIT_SYNC:-0}"
  export CONN_GPUI_THEME="${CONN_GPUI_THEME:-dark-mono}"
  FEATURES="$FEATURES automation"
else
  # Live mode: conn-app reconnects the saved Orbit Node once the Hub confirms it and adopts
  # the live Orbit profile & theme without overriding env vars.
  unset CONN_GPUI_AUTOMATION
fi

if [[ -n "${CONN_GPUI_EXTRA_FEATURES:-}" ]]; then
  FEATURES="$FEATURES $CONN_GPUI_EXTRA_FEATURES"
fi

INTERACTIVE_ARGS=()
if [[ ! -t 0 ]]; then
  INTERACTIVE_ARGS+=(--interactive false)
fi

TEAM_ID="${CONN_APPLE_TEAM_ID:-9SVJ4SYB9B}"
BUNDLE_ID="${CONN_BUNDLE_ID:-dev.hardimpact.conn.dev}"
DEV_APP_BUNDLE="$ROOT/target/dx/conn/debug/macos/Conn.app"
DEV_ENTITLEMENTS="${CONN_DEV_ENTITLEMENTS:-$ROOT/scripts/dev-entitlements.plist}"

pick_signing_identity() {
  if [[ -n "${CONN_DEV_SIGNING_IDENTITY:-}" ]]; then
    echo "$CONN_DEV_SIGNING_IDENTITY"
    return
  fi
  local hash
  hash="$(security find-identity -v -p codesigning 2>/dev/null \
    | awk -v team="(${TEAM_ID})" '/Developer ID Application:/ && index($0, team) { print $2; exit }')"
  if [[ -n "$hash" ]]; then
    echo "$hash"
  else
    echo "-"
  fi
}

CODESIGN_ARGS=()
SIGN_IDENTITY="$(pick_signing_identity)"
# Build every prerequisite before the live bundle is relinked or touched, so a failed build
# leaves the installed app and its link as they were.
# Keep the out-of-process declarative browser panel binary current alongside conn-app.
(cd "$ROOT/../.." && cargo build -p conn-browser-panel)
# Commander links no CEF: its web pages live in the persistent CEF host, which the app dx runs
# finds through CONN_CEF_HOST_BIN (dx's bundle has no nested host).
(cd "$ROOT" && cargo build -p conn-cef-host --bin conn-cef-host)
CEF_HOST_TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"
[[ "$CEF_HOST_TARGET" == /* ]] || CEF_HOST_TARGET="$ROOT/$CEF_HOST_TARGET"
export CONN_CEF_HOST_BIN="$CEF_HOST_TARGET/debug/conn-cef-host"
[[ -x "$CONN_CEF_HOST_BIN" ]] || { echo "error: missing $CONN_CEF_HOST_BIN after building it" >&2; exit 1; }
# The persistent web-panel service: the development app starts this build (CONN_PANEL_SERVICE_BIN,
# honored by development builds only), and the codesign wrapper installs a signed copy in the
# bundle's Contents/MacOS.
(cd "$ROOT" && cargo build -p conn-panel-service --bin conn-panel-service)
export CONN_PANEL_SERVICE_BIN="$CEF_HOST_TARGET/debug/conn-panel-service"
[[ -x "$CONN_PANEL_SERVICE_BIN" ]] || { echo "error: missing $CONN_PANEL_SERVICE_BIN after building it" >&2; exit 1; }
if [[ "$SIGN_IDENTITY" != "-" ]]; then
  # Vault Mac is App-Sandboxed and verifies the parent's code signature on disk, so in live mode
  # place the signed dev bundle in `/Applications` (matching `scripts/bundle-app.sh --install`)
  # and point `dx`'s `Conn.app` staging path at it. dx names the bundle after the binary
  # (`conn` -> `Conn`); the installed copy is `Conn Dev.app`, never the release `Conn.app`, and
  # the codesign wrapper names it Conn Dev.
  if [[ "$SANDBOX" == "0" ]]; then
    INSTALL_APP="${CONN_DEV_APP_INSTALL_PATH:-/Applications/Conn Dev.app}"
    # Never build into another app that holds the name (the release app is `Conn.app`).
    # Only read the id of an app that exists: PlistBuddy prints "File Doesn't Exist, Will
    # Create…" on stdout for a missing plist, which must not count as a foreign id.
    INSTALLED_ID=""
    if [[ -f "$INSTALL_APP/Contents/Info.plist" ]]; then
      INSTALLED_ID="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$INSTALL_APP/Contents/Info.plist" 2>/dev/null || true)"
    fi
    if [[ -n "$INSTALLED_ID" && "$INSTALLED_ID" != "$BUNDLE_ID" ]]; then
      echo "$INSTALL_APP is $INSTALLED_ID, not $BUNDLE_ID; rename it or set CONN_DEV_APP_INSTALL_PATH" >&2
      exit 1
    fi
    if [[ -w "$(dirname "$INSTALL_APP")" ]]; then
      mkdir -p "$(dirname "$DEV_APP_BUNDLE")" "$INSTALL_APP"
      if [[ -L "$DEV_APP_BUNDLE" ]]; then
        if [[ "$(readlink "$DEV_APP_BUNDLE")" != "$INSTALL_APP" ]]; then
          rm -f "$DEV_APP_BUNDLE"
          ln -s "$INSTALL_APP" "$DEV_APP_BUNDLE"
        fi
      else
        rm -rf "$DEV_APP_BUNDLE"
        ln -s "$INSTALL_APP" "$DEV_APP_BUNDLE"
      fi
    fi
  fi

  rm -f "$DEV_APP_BUNDLE/index.html"
  export CONN_DX_SIGN_BUNDLE="$DEV_APP_BUNDLE"
  export CONN_DX_ICON="$ROOT/icons/Conn.icns"
  export CONN_DX_APP_NAME="Conn Dev"
  export CONN_DX_SIGN_IDENTITY="$SIGN_IDENTITY"
  export CONN_DX_BUNDLE_ID="$BUNDLE_ID"
  export PATH="$ROOT/scripts/dx-codesign:$PATH"
  CODESIGN_ARGS+=(
    --codesign true
    --apple-team-id "$SIGN_IDENTITY"
    --apple-entitlements "$DEV_ENTITLEMENTS"
  )
fi

cd "$ROOT"
exec "$DX_BIN" serve \
  --platform macos \
  --package conn-app \
  --bin conn \
  --features "$FEATURES" \
  --hot-patch \
  --open false \
  ${CODESIGN_ARGS[@]+"${CODESIGN_ARGS[@]}"} \
  "${INTERACTIVE_ARGS[@]}" \
  --addr 127.0.0.1 \
  --port "$DX_PORT"
