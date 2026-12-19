#!/usr/bin/env bash
# ConnTests scheme pre-action: installs the test-only Fleet Root CA
# (ConnTests/Fixtures/panel-test-fleet-root-ca.pem) as a trusted root in the destination
# simulator, so PanelBridgeTests exercises WebKit's real certificate evaluation.
#
# Xcode exports TARGET_DEVICE_IDENTIFIER for the test destination; pass a UDID as $1 to run it
# by hand. A device build has nothing to install and exits quietly.
set -euo pipefail

IOS_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CA="$IOS_ROOT/ConnTests/Fixtures/panel-test-fleet-root-ca.pem"
UDID="${1:-${TARGET_DEVICE_IDENTIFIER:-}}"
LOG="${TMPDIR:-/tmp}/conn-panel-test-root-ca.log"

if [[ -z "$UDID" ]] || ! xcrun simctl list devices | grep -q "$UDID"; then
  echo "No simulator destination; nothing to install." >"$LOG"
  exit 0
fi
{
  xcrun simctl bootstatus "$UDID" -b >/dev/null
  xcrun simctl keychain "$UDID" add-root-cert "$CA"
  echo "Installed $CA in $UDID"
} >"$LOG" 2>&1
