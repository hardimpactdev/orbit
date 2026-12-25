#!/usr/bin/env bash
# Runs inside nick-vm (from a private nckrtl/conn checkout, in apps/gpui): builds
# conn-app with automation, bundles it, and opens it against the VM's disposable
# conn-server at a fixed window frame for side-by-side captures with real Conn.
#
#   scripts/vm-run.sh [theme]      # default theme conn-light
#   scripts/vm-run.sh stop
#
# Drafts, browser profile and control socket are the app's own, as with run-app.sh.
set -euo pipefail
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEV="${CONN_GPUI_DEV:-/tmp/conn-gpui-dev}"
APP="$ROOT/target/debug/Conn Dev.app"
source "$ROOT/scripts/automation-app.sh"

if [[ "${1:-}" == "stop" ]]; then
  stop_app
  exit 0
fi

THEME="${1:-conn-light}"
stop_app
(cd "$ROOT/../.." && cargo build -p conn-browser-panel 2>&1 | tail -1)
(cd "$ROOT" && cargo build -p conn-app --features automation 2>&1 | tail -1)
"$ROOT/scripts/bundle-app.sh" debug >/dev/null
rm -f "$DEV/automation-port"
EXTRA=()
[[ -n "${CONN_GPUI_VIBRANCY_MATERIAL:-}" ]] && EXTRA+=(--env "CONN_GPUI_VIBRANCY_MATERIAL=$CONN_GPUI_VIBRANCY_MATERIAL")
[[ -n "${CONN_GPUI_VIBRANCY_STATE:-}" ]] && EXTRA+=(--env "CONN_GPUI_VIBRANCY_STATE=$CONN_GPUI_VIBRANCY_STATE")
[[ -n "${CONN_GPUI_METAL_DISPLAY_LINK:-}" ]] && EXTRA+=(--env CONN_GPUI_METAL_DISPLAY_LINK=1)
open -n "$APP" ${EXTRA[@]+"${EXTRA[@]}"} \
  --env CONN_WEB_TRACE=1 \
  --env CONN_GPUI_FRAME_LOG=1 \
  --env CONN_GPUI_WINDOW=20,41,1440,900 \
  --env CONN_GPUI_AUTOMATION="$DEV/automation-port" \
  --env CONN_GPUI_CONFIG_DIR="${CONN_GPUI_CONFIG_DIR:-$DEV/config}" \
  --env CONN_GPUI_CEF_DIR="${CONN_GPUI_CEF_DIR:-$DEV/cef}" \
  --env CONN_GPUI_CONTROL_STATE_DIR="${CONN_GPUI_CONTROL_STATE_DIR:-$DEV/state}" \
  --env CONN_GPUI_THEME="$THEME" \
  --stdout "$DEV/app.log" --stderr "$DEV/app.log"
record_app "$APP"
# The app has no direct-connect env var: connect the window through the automation hook.
"$ROOT/scripts/connect-dev-server.sh" "$DEV/automation-port" "http://127.0.0.1:3891" "$DEV/bearer"
echo "conn-gpui pid $(cat "$DEV/app.pid"), automation port $(cat "$DEV/automation-port" 2>/dev/null)"
