#!/usr/bin/env bash
# Connects a running automation build of conn-app to a disposable dev server.
#
#   scripts/connect-dev-server.sh <automation-port-file> <server-url> <token-file>
#
# Conn Desktop has no direct-connect setting or env var: it connects only to Orbit targets the
# Hub confirms. Builds with the `automation` feature (never a release) accept the
# `connect-dev-server` command, which reads the bearer from <token-file>. Waits for the port
# file for CONN_DEV_CONNECT_WAIT tenths of a second (default 300).
set -euo pipefail
PORT_FILE="${1:?automation port file}"
URL="${2:?server url}"
TOKEN_FILE="${3:?token file}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
for _ in $(seq 1 "${CONN_DEV_CONNECT_WAIT:-300}"); do [[ -s "$PORT_FILE" ]] && break; sleep 0.1; done
if [[ ! -s "$PORT_FILE" ]]; then
  echo "connect-dev-server: no automation port in $PORT_FILE" >&2
  exit 1
fi
REQUEST="$(python3 -c 'import json, sys; print(json.dumps({"cmd": "connect-dev-server", "url": sys.argv[1], "token_file": sys.argv[2]}))' "$URL" "$TOKEN_FILE")"
CONN_GPUI_AUTOMATION="$PORT_FILE" python3 "$ROOT/scripts/automate.py" "$REQUEST" >/dev/null
echo "connected the app to $URL"
