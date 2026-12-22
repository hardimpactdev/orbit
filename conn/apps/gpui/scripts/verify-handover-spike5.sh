#!/usr/bin/env bash
# Spike 5: verifies a live update handover in an unlocked macOS session (macOS 27).
#
# Opt-in and interactive: it needs a logged-in, unlocked GUI session, an installed
# Commander bundle that is running, and a newer compatible build of the same bundle that the
# operator installs while the script waits. It never builds, installs, kills or launches
# Commander itself; it reads Commander's own `handover.log` and the window server.
#
#   CONN_SPIKE5=1 scripts/verify-handover-spike5.sh foreground   # (a) + (b): click "Update ready"
#   CONN_SPIKE5=1 scripts/verify-handover-spike5.sh background   # (c): idle auto-reload, unfocused
#
# What it proves:
#   (a) The occluded pre-warmed guest painted a rendered Observer frame before GO
#       (`observer painted=true`, `prewarm_ready ... observer=Some(Painted)` or NoVisiblePage).
#   (b) Foreground swap: `Accessory -> Regular` promotion, `take_over active=true waited_ms=0`,
#       `click_to_done_ms` reported (target ~85 ms), and one Commander Dock icon throughout.
#   (c) Background or other-Space auto-reload: `go active=false`, no activation asked, the
#       frontmost app and the active Space unchanged.
#
# Environment:
#   CONN_SPIKE5=1            required; anything else exits 0 without doing anything.
#   CONN_GPUI_CONFIG_DIR     Commander's config dir (default ~/Library/Application Support/conn-gpui).
#   SPIKE5_APP_NAME          the bundle's process name (default "Commander").
#   SPIKE5_TIMEOUT_S         how long to wait for each phase (default 900).
#   SPIKE5_TARGET_MS         click_to_done_ms budget for (b) (default 150; the 6a target is ~85).
set -euo pipefail

if [[ "${CONN_SPIKE5:-}" != "1" ]]; then
  echo "spike5: opt-in only; set CONN_SPIKE5=1 to run it in an unlocked macOS session" >&2
  exit 0
fi
if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "spike5: needs macOS" >&2
  exit 2
fi

mode="${1:-}"
case "$mode" in
  foreground | background) ;;
  *)
    echo "usage: CONN_SPIKE5=1 $0 foreground|background" >&2
    exit 2
    ;;
esac

config_dir="${CONN_GPUI_CONFIG_DIR:-$HOME/Library/Application Support/conn-gpui}"
log="$config_dir/logs/handover.log"
app_name="${SPIKE5_APP_NAME:-Commander}"
timeout_s="${SPIKE5_TIMEOUT_S:-900}"
target_ms="${SPIKE5_TARGET_MS:-150}"

fail() {
  echo "spike5: FAIL: $*" >&2
  exit 1
}
pass() { echo "spike5: ok: $*"; }

# The session must be unlocked: a locked screen stops window ordering and frames.
if ioreg -n Root -d1 -a 2>/dev/null | grep -q "CGSSessionScreenIsLocked"; then
  fail "the screen is locked; unlock the session and run again"
fi

frontmost() {
  osascript -e 'tell application "System Events" to get unix id of first process whose frontmost is true' 2>/dev/null || echo 0
}

# Commander processes that show in the Dock (`background only` false).
dock_icons() {
  osascript -e "tell application \"System Events\" to count (every process whose name is \"$app_name\" and background only is false)" 2>/dev/null || echo 0
}

# Lines appended to handover.log since this run started.
mkdir -p "$(dirname "$log")"
touch "$log"
start_bytes=$(wc -c <"$log" | tr -d ' ')
new_lines() { tail -c +"$((start_bytes + 1))" "$log"; }

wait_for() {
  local pattern="$1" what="$2" waited=0
  until new_lines | grep -Eq "$pattern"; do
    if ((waited >= timeout_s)); then
      fail "timed out waiting for $what"
    fi
    sleep 1
    waited=$((waited + 1))
  done
}

pgrep -x "$app_name" >/dev/null || fail "$app_name is not running"

echo "spike5: install a newer compatible build of $app_name now; waiting for its pre-warm"
wait_for 'prewarm_ready ' "the pre-warmed guest to say READY"
ready_line=$(new_lines | grep -E 'prewarm_ready ' | tail -1)
echo "spike5: $ready_line"

# (a) the occluded guest painted before GO.
if new_lines | grep -Eq 'observer painted=true' ||
  grep -Eq 'observer=Some\((Painted|NoVisiblePage)\)' <<<"$ready_line"; then
  pass "(a) the occluded guest had a rendered Observer frame (or no visible page) before GO"
else
  fail "(a) READY came without a rendered Observer frame: $ready_line"
fi
[[ "$(dock_icons)" -le 1 ]] || fail "a second $app_name Dock icon appeared during the pre-warm"
pass "one Dock icon while the guest is warm (Accessory)"

if [[ "$mode" == "foreground" ]]; then
  echo "spike5: click \"Update ready\" in $app_name (keep it frontmost)"
  max_icons=0
  waited=0
  until new_lines | grep -Eq 'outcome cutover_complete'; do
    icons=$(dock_icons)
    ((icons > max_icons)) && max_icons=$icons
    ((waited >= timeout_s * 10)) && fail "timed out waiting for the cutover"
    sleep 0.1
    waited=$((waited + 1))
  done
  ((max_icons <= 1)) || fail "(b) a second Dock icon appeared during the swap ($max_icons)"
  new_lines | grep -Eq 'prewarm_promoted policy=regular active=true' ||
    fail "(b) no Accessory -> Regular promotion with GO active"
  take_over=$(new_lines | grep -E 'take_over active=true' | tail -1)
  [[ -n "$take_over" ]] || fail "(b) the guest did not take over active"
  grep -Eq 'waited_ms=0 ' <<<"$take_over" || fail "(b) activation waited: $take_over"
  done_line=$(new_lines | grep -E 'outcome cutover_complete' | tail -1)
  click_ms=$(sed -nE 's/.*click_to_done_ms=([0-9]+).*/\1/p' <<<"$done_line")
  [[ -n "$click_ms" ]] || fail "(b) no click_to_done_ms in: $done_line"
  ((click_ms <= target_ms)) || fail "(b) click_to_done_ms=$click_ms above $target_ms"
  pass "(b) Accessory -> Regular, waited_ms=0, click_to_done_ms=$click_ms, one Dock icon"
  exit 0
fi

# (c) background auto-reload: Settings -> General -> "Reload updates when idle" must be on.
echo "spike5: turn on Settings > General > Reload updates when idle in $app_name if it is off,"
echo "spike5: then bring another app to the front (or move to another Space) and leave the"
echo "spike5: machine idle; the swap happens after at least 10 s without input to $app_name"
sleep 5
front_before=$(frontmost)
[[ "$front_before" != "0" ]] || fail "(c) cannot read the frontmost app"
pgrep -x "$app_name" | grep -qx "$front_before" &&
  fail "(c) $app_name is frontmost; bring another app forward first"
wait_for 'outcome cutover_complete' "the automatic cutover"
new_lines | grep -Eq 'auto_reload prewarm_used=true' || fail "(c) the cutover was not an auto-reload"
new_lines | grep -Eq 'go active=false' || fail "(c) GO was activating"
if new_lines | grep -Eq 'yield_to pid=|take_over active=true'; then
  fail "(c) an activation was asked during a background swap"
fi
front_after=$(frontmost)
[[ "$front_after" == "$front_before" ]] ||
  fail "(c) focus moved from pid $front_before to pid $front_after"
[[ "$(dock_icons)" -le 1 ]] || fail "(c) a second Dock icon remained"
pass "(c) background auto-reload kept pid $front_before frontmost and asked no activation"
echo "spike5: check by eye that the active Space did not switch"
