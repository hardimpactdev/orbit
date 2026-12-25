#!/usr/bin/env bash
# Builds conn-app with the automation hook and runs it against the disposable dev server
# (scripts/dev-server.sh). Writes the app PID to $DEV/app.pid; stop with `scripts/run-app.sh stop`.
# An installed Conn may run beside the app: it keeps its drafts and session in $DEV/config, and its
# browser profile and host in $DEV/cef, where the first run downloads Chromium again. Sharing the
# profile would replace the other app's browser host and close its pages. CONN_GPUI_CONFIG_DIR and
# CONN_GPUI_CEF_DIR name other folders.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEV="${CONN_GPUI_DEV:-/tmp/conn-gpui-dev}"
PORT="${CONN_GPUI_PORT:-3891}"
source "$ROOT/scripts/automation-app.sh"
if [[ "${1:-}" == "stop" ]]; then
  stop_app
  exit 0
fi
"$ROOT/scripts/dev-server.sh" start >/dev/null
BIN_SERVER="$ROOT/target-conn-server/release/conn-server"
if [[ ! -s "$DEV/bearer" ]]; then
  "$BIN_SERVER" auth session issue --state-dir "$DEV/state" --token-only --label conn-gpui \
    > "$DEV/bearer"
fi
(cd "$ROOT/../.." && cargo build -p conn-browser-panel)
(cd "$ROOT" && cargo build -p conn-app --features automation ${CARGO_FLAGS:-})
# A bundled .app activates like a normal app (clicks and keys reach it); a bare binary does not.
BUNDLE_ARGS=(debug)
if [[ "${1:-}" == "--applications" || "${CONN_INSTALL_APPLICATIONS:-0}" == "1" ]]; then
  BUNDLE_ARGS+=(--install)
fi
APP_PATH="$("$ROOT/scripts/bundle-app.sh" "${BUNDLE_ARGS[@]}" | tail -n 1)"
rm -f "$DEV/automation-port" "$DEV/app.pid" "$DEV/app.process"
open -n "$APP_PATH" \
  --env CONN_GPUI_AUTOMATION="$DEV/automation-port" \
  --env CONN_GPUI_CONFIG_DIR="${CONN_GPUI_CONFIG_DIR:-$DEV/config}" \
  --env CONN_GPUI_CEF_DIR="${CONN_GPUI_CEF_DIR:-$DEV/cef}" \
  --env CONN_GPUI_CONTROL_STATE_DIR="${CONN_GPUI_CONTROL_STATE_DIR:-$DEV/state}" \
  --env CONN_GPUI_ORBIT_SYNC="${CONN_GPUI_ORBIT_SYNC:-0}" \
  --env CONN_GPUI_THEME="${CONN_GPUI_THEME:-dark-mono}" \
  --env CONN_GPUI_BROWSER_URL="${CONN_GPUI_BROWSER_URL:-}" \
  --stdout "$DEV/app.log" --stderr "$DEV/app.log"
record_app "$APP_PATH"
# The app has no direct-connect env var: connect the window through the automation hook.
"$ROOT/scripts/connect-dev-server.sh" "$DEV/automation-port" "http://127.0.0.1:$PORT" "$DEV/bearer"
echo "app pid $(cat "$DEV/app.pid"), automation port $(cat "$DEV/automation-port")"
