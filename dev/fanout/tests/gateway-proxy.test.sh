#!/usr/bin/env bash
# Tests of the inner Gateway egress proxy drop-in and api.github.com check:
#   - INNER_PROXY_LOOKUP_SH (reading the fleet proxy from the inner guests' Incus config)
#   - GATEWAY_PROXY_SH (prefix-named drop-in rendering, idempotent reload/restart, input validation)
#   - GATEWAY_GITHUB_CHECK_SH (verifying the live Gateway process's proxy env reaches api.github.com)
#   - inner-setup.sh cloud-init drop-in for the gateway guest
#   bash dev/fanout/tests/gateway-proxy.test.sh
set -uo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
fail=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got '$2', want '$3'"; fail=1; fi; }
stub=$(mktemp -d); trap 'rm -rf "$stub"' EXIT

# Pull the remote scripts and defaults straight from fanout-common.sh.
eval "$(FANOUT_HOST=beast PROG=t bash -c '
  . "$1/fanout-common.sh"
  printf "INNER_NAME_PREFIX=%q\n" "$INNER_NAME_PREFIX"
  printf "INNER_NO_PROXY=%q\n" "$INNER_NO_PROXY"
  printf "INNER_PROXY_LOOKUP_SH=%q\n" "$INNER_PROXY_LOOKUP_SH"
  printf "GATEWAY_PROXY_SH=%q\n" "$GATEWAY_PROXY_SH"
  printf "GATEWAY_GITHUB_CHECK_SH=%q\n" "$GATEWAY_GITHUB_CHECK_SH"
' t "$HERE")"

check "default prefix is orbit" "$INNER_NAME_PREFIX" "orbit"
check "default NO_PROXY covers loopback and inner fleet" "$INNER_NO_PROXY" "localhost,127.0.0.1,::1,10.232.2.0/24"

# --- 1. INNER_PROXY_LOOKUP_SH ---
cat >"$stub/incus" <<'S'
#!/usr/bin/env bash
if [ "$1 $2" = "config get" ]; then
  cat "$FAKE_GUESTS/$3/$4" 2>/dev/null || true
  exit 0
fi
echo "unexpected incus $*" >&2
exit 1
S
chmod +x "$stub/incus"
guests=$stub/guests
mkdir -p "$guests/gateway" "$guests/app-dev" "$guests/app-prod"

lookup() { env PATH="$stub:$PATH" FAKE_GUESTS="$guests" sh -c "$INNER_PROXY_LOOKUP_SH" proxy gateway app-dev app-prod 2>&1; }

out=$(lookup); rc=$?
check "lookup fails when no guest has a proxy" "$rc" 1

echo "http://10.253.0.1:3128" >"$guests/app-dev/environment.HTTP_PROXY"
check "lookup falls back to app-dev HTTP_PROXY" "$(lookup)" "http://10.253.0.1:3128"

echo "http://10.232.2.1:3128" >"$guests/gateway/environment.HTTPS_PROXY"
check "lookup prefers gateway HTTPS_PROXY (rebound on Shark/Sabre)" "$(lookup)" "http://10.232.2.1:3128"

# --- 2. GATEWAY_PROXY_SH ---
cat >"$stub/systemctl" <<'S'
#!/bin/sh
if [ "$1" = "show" ]; then
  printf '%s\n' "${FAKE_MAIN_PID:-0}"
  exit 0
fi
echo "$*" >>"$FAKE_SYSTEMCTL_LOG"
S
chmod +x "$stub/systemctl"

sys_log=$stub/systemctl.log
dropin_dir=$stub/etc/systemd/system/orbit-gateway.service.d
gw_proxy() {
  env PATH="$stub:$PATH" FAKE_SYSTEMCTL_LOG="$sys_log" \
    sh -c "$GATEWAY_PROXY_SH" proxy "$@" 2>&1
}

out=$(gw_proxy "$dropin_dir" "$INNER_NAME_PREFIX" "http://10.253.0.1:3128" "$INNER_NO_PROXY" "orbit-gateway"); rc=$?
check "first write exits 0" "$rc" 0
check "first write reports update" "$out" "orbit-egress-proxy.conf updated (http://10.253.0.1:3128)"
dropin="$dropin_dir/orbit-egress-proxy.conf"
check "drop-in file created at <prefix>-egress-proxy.conf" "$([ -f "$dropin" ] && echo yes || echo no)" "yes"
mode=$(python3 -c 'import os,sys; print(oct(os.stat(sys.argv[1]).st_mode & 0o777))' "$dropin")
check "drop-in mode is 0o644" "$mode" "0o644"

want_dropin='# Managed by Orbit fan-out: inner Gateway egress through the fleet proxy.
[Service]
Environment="HTTP_PROXY=http://10.253.0.1:3128"
Environment="HTTPS_PROXY=http://10.253.0.1:3128"
Environment="NO_PROXY=localhost,127.0.0.1,::1,10.232.2.0/24"
Environment="http_proxy=http://10.253.0.1:3128"
Environment="https_proxy=http://10.253.0.1:3128"
Environment="no_proxy=localhost,127.0.0.1,::1,10.232.2.0/24"'
check "rendered drop-in matches expected content" "$(cat "$dropin")" "$want_dropin"
check "first write runs daemon-reload then try-restart" "$(tr '\n' ';' <"$sys_log")" "daemon-reload;try-restart orbit-gateway;"

: >"$sys_log"
out=$(gw_proxy "$dropin_dir" "$INNER_NAME_PREFIX" "http://10.253.0.1:3128" "$INNER_NO_PROXY" "orbit-gateway"); rc=$?
check "second identical run exits 0" "$rc" 0
check "second identical run prints nothing" "$out" ""
check "second identical run does not reload or restart" "$(cat "$sys_log")" ""

# Trailing slash normalizes to the same URL: still a no-op.
out=$(gw_proxy "$dropin_dir" "$INNER_NAME_PREFIX" "http://10.253.0.1:3128/" "$INNER_NO_PROXY" "orbit-gateway"); rc=$?
check "trailing slash normalizes without reload" "$rc:$(cat "$sys_log")" "0:"

# Proxy change (e.g. Shark/Sabre inner proxy) updates file and reloads + restarts.
out=$(gw_proxy "$dropin_dir" "$INNER_NAME_PREFIX" "http://10.232.2.1:3128" "$INNER_NO_PROXY" "orbit-gateway"); rc=$?
check "proxy update exits 0" "$rc" 0
check "proxy update writes new address" "$(grep -c 'HTTPS_PROXY=http://10.232.2.1:3128' "$dropin")" "1"
check "proxy update runs daemon-reload then try-restart" "$(tr '\n' ';' <"$sys_log")" "daemon-reload;try-restart orbit-gateway;"

# NO_PROXY change updates file and reloads + restarts.
: >"$sys_log"
out=$(gw_proxy "$dropin_dir" "$INNER_NAME_PREFIX" "http://10.232.2.1:3128" "localhost,127.0.0.1,::1,10.232.2.0/24,.omega" "orbit-gateway"); rc=$?
check "NO_PROXY update exits 0" "$rc" 0
check "NO_PROXY update runs daemon-reload then try-restart" "$(tr '\n' ';' <"$sys_log")" "daemon-reload;try-restart orbit-gateway;"

# Custom prefix follows Omega's naming rule (<prefix>-egress-proxy.conf, <prefix>-gateway).
: >"$sys_log"
omega_dir=$stub/etc/systemd/system/orbit-omega-gateway.service.d
out=$(gw_proxy "$omega_dir" "orbit-omega" "http://10.253.0.1:3128" "$INNER_NO_PROXY"); rc=$?
check "custom prefix exits 0" "$rc" 0
check "custom prefix file name" "$([ -f "$omega_dir/orbit-omega-egress-proxy.conf" ] && echo yes || echo no)" "yes"
check "custom prefix restarts <prefix>-gateway" "$(tr '\n' ';' <"$sys_log")" "daemon-reload;try-restart orbit-omega-gateway;"

# Validation rejects malformed inputs without writing or restarting.
: >"$sys_log"
bad_dir=$stub/bad
for bad_proxy in "" "https://10.253.0.1:3128" "http://user:pass@10.253.0.1:3128" "http://10.253.0.1:3128/path" "http://10.253.0.1:0" "http://10.253.0.1" "http://10.253.0.1:3128 extra"; do
  gw_proxy "$bad_dir" "orbit" "$bad_proxy" "$INNER_NO_PROXY" >/dev/null; rc=$?
  check "rejects bad proxy '$bad_proxy'" "$rc" 1
done
gw_proxy "$bad_dir" "../bad" "http://10.253.0.1:3128" "$INNER_NO_PROXY" >/dev/null
check "rejects bad prefix" "$?" 1
gw_proxy "$bad_dir" "orbit" "http://10.253.0.1:3128" "localhost, bad" >/dev/null
check "rejects bad NO_PROXY" "$?" 1
check "rejected calls never touch systemctl or create dir" "$([ ! -d "$bad_dir" ] && [ ! -s "$sys_log" ] && echo clean || echo dirty)" "clean"

# --- 3. GATEWAY_GITHUB_CHECK_SH ---
curl_log=$stub/curl.log
cat >"$stub/curl" <<'S'
#!/bin/sh
printf 'HTTPS_PROXY=%s NO_PROXY=%s HTTP_PROXY=%s ARGS=%s\n' "${HTTPS_PROXY:-}" "${NO_PROXY:-}" "${HTTP_PROXY:-}" "$*" >"$FAKE_CURL_LOG"
if [ "${FAKE_CURL_RC:-0}" != 0 ]; then
  echo "curl: (7) Failed to connect" >&2
  exit "${FAKE_CURL_RC}"
fi
printf '%s' "${FAKE_CURL_CODE:-200}"
S
chmod +x "$stub/curl"

fake_proc=$stub/proc
mkdir -p "$fake_proc/4242"
printf 'ORBIT_TOKEN=super-secret-token\0APP_KEY=base64:secretkey\0HTTPS_PROXY=http://10.253.0.1:3128\0NO_PROXY=localhost,127.0.0.1,::1,10.232.2.0/24\0' \
  >"$fake_proc/4242/environ"

gh_check() {
  env PATH="$stub:$PATH" \
    HTTPS_PROXY="http://198.51.100.9:3128" HTTP_PROXY="http://198.51.100.9:3128" NO_PROXY="decoy" \
    FAKE_CURL_LOG="$curl_log" "$@" \
    sh -c "$GATEWAY_GITHUB_CHECK_SH" github orbit-gateway 10.232.2.0/24 "$fake_proc" 2>&1
}

out=$(gh_check FAKE_MAIN_PID=4242 FAKE_CURL_CODE=200); rc=$?
check "github check passes with valid PID environ and 200" "$rc" 0
check "github check reports proxy and status" "$out" "api.github.com 200 via http://10.253.0.1:3128 (NO_PROXY=localhost,127.0.0.1,::1,10.232.2.0/24)"
check "github check uses PID proxy, ignores outer decoy" "$(grep -c '^HTTPS_PROXY=http://10.253.0.1:3128 NO_PROXY=localhost,127.0.0.1,::1,10.232.2.0/24 HTTP_PROXY= ' "$curl_log")" "1"
check "github check targets https://api.github.com/rate_limit" "$(grep -c 'https://api.github.com/rate_limit' "$curl_log")" "1"
check "github check never prints secrets" "$(printf '%s' "$out" | grep -cE 'super-secret-token|secretkey')" "0"

out=$(gh_check FAKE_MAIN_PID=0); rc=$?
check "github check fails when service stopped (MainPID=0)" "$rc" 1

mkdir -p "$fake_proc/4243"
printf 'ORBIT_TOKEN=super-secret-token\0' >"$fake_proc/4243/environ"
out=$(gh_check FAKE_MAIN_PID=4243); rc=$?
check "github check fails when PID lacks HTTPS_PROXY despite outer shell proxy" "$rc" 1
check "missing-proxy error leaks no secret" "$(printf '%s' "$out" | grep -c 'super-secret-token')" "0"

mkdir -p "$fake_proc/4244"
printf 'HTTPS_PROXY=http://10.253.0.1:3128\0NO_PROXY=localhost\0' >"$fake_proc/4244/environ"
out=$(gh_check FAKE_MAIN_PID=4244); rc=$?
check "github check fails when NO_PROXY omits inner fleet CIDR" "$rc" 1

out=$(gh_check FAKE_MAIN_PID=4242 FAKE_CURL_CODE=503); rc=$?
check "github check fails on non-200 HTTP response" "$rc" 1

out=$(gh_check FAKE_MAIN_PID=4242 FAKE_CURL_RC=7); rc=$?
check "github check fails when curl exits non-zero" "$rc" 1

# --- 4. inner-setup.sh includes the gateway drop-in ---
check "inner-setup.sh writes orbit-egress-proxy.conf for gateway" \
  "$(grep -c '/etc/systemd/system/orbit-gateway.service.d/orbit-egress-proxy.conf' "$HERE/inner-setup.sh")" "1"

exit "$fail"
