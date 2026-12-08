#!/usr/bin/env bash
# Tests of what the base keeps in its inner fleet: the inner guests' limits (inner-setup.sh limits) and the inner
# gateway.env (GATEWAY_ENV_SH in fanout-common.sh).
#   bash dev/fanout/tests/inner.test.sh
set -uo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
fail=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got '$2', want '$3'"; fail=1; fi; }
stub=$(mktemp -d); trap 'rm -rf "$stub"' EXIT

# A fake `incus` over a folder of guests: $stub/guests/<name>/<key> holds a config value; `config set` writes it.
cat >"$stub/incus" <<'S'
#!/usr/bin/env bash
g=$FAKE_GUESTS
case "$1 ${2:-}" in
  "info "*) [ -d "$g/$2" ] ;;
  "config get") cat "$g/$3/$4" 2>/dev/null; true ;;
  "config set") echo "${4#*=}" >"$g/$3/${4%%=*}"; echo "$3 ${4}" >>"$g/log" ;;
  *) echo "unexpected incus $*" >&2; exit 1 ;;
esac
S
chmod +x "$stub/incus"
guests=$stub/guests
for n in gateway app-dev app-prod; do
  mkdir -p "$guests/$n"; echo 2 >"$guests/$n/limits.cpu"; echo 5GiB >"$guests/$n/limits.memory"; echo 5GiB >"$guests/$n/limits.memory.swap"
done
echo 4GiB >"$guests/gateway/limits.memory"; echo 4GiB >"$guests/gateway/limits.memory.swap"
limits() { env PATH="$stub:$PATH" FAKE_GUESTS="$guests" bash "$HERE/inner-setup.sh" limits 2>&1; }

out=$(limits); rc=$?
check "limits exits 0" "$rc" 0
check "app-prod gets room for a deploy beside a live release" "$(cat "$guests/app-prod/limits.memory")" 28GiB
check "only app-prod's memory changed" "$(cat "$guests/log")" "app-prod limits.memory=28GiB"
check "limits says what changed" "$out" "app-prod: limits.memory=28GiB"
check "a second run changes nothing" "$(limits)" ""
rm -r "$guests/app-dev"
limits >/dev/null; check "a missing guest fails" "$?" 1

# The gateway.env step, with a fake systemctl that records the restart.
printf '#!/bin/sh\necho "$*" >>"%s/systemctl.log"\n' "$stub" >"$stub/systemctl"; chmod +x "$stub/systemctl"
env_sh=$(FANOUT_HOST=beast PROG=t bash -c '. "$1/fanout-common.sh"; printf %s "$GATEWAY_ENV_SH"' t "$HERE")
env_file=$stub/gateway.env
gw_env() { env PATH="$stub:$PATH" sh -c "$env_sh" env "$env_file" omega gateway 10.232.2.11 10.232.2.0/24 2>&1; }

printf 'APP_KEY=base64:k\n' >"$env_file"
gw_env >/dev/null
check "the suffix is added" "$(grep -c '^ORBIT_DOMAIN_SUFFIX=omega$' "$env_file")" 1
check "the Gateway serving node is added" "$(grep '^ORBIT_SERVING_NODE=' "$env_file")" "ORBIT_SERVING_NODE=gateway"
check "the Gateway serving address is added" "$(grep '^ORBIT_SERVING_ADDRESS=' "$env_file")" "ORBIT_SERVING_ADDRESS=10.232.2.11"
check "the inner WireGuard subnet is added" "$(grep '^ORBIT_WIREGUARD_CIDR=' "$env_file")" "ORBIT_WIREGUARD_CIDR=10.232.2.0/24"
check "the key is kept" "$(grep -c '^APP_KEY=base64:k$' "$env_file")" 1
check "the Gateway restarts after a change" "$(cat "$stub/systemctl.log")" "try-restart orbit-gateway"
rm "$stub/systemctl.log"
check "a second run prints nothing" "$(gw_env)" ""
check "a second run restarts nothing" "$(cat "$stub/systemctl.log" 2>/dev/null)" ""
printf 'ORBIT_DOMAIN_SUFFIX=orbit\nORBIT_SERVING_ADDRESS=10.232.2.99\nORBIT_WIREGUARD_CIDR=10.44.0.0/24\n' >"$env_file"
gw_env >/dev/null
check "another suffix is replaced" "$(grep '^ORBIT_DOMAIN_SUFFIX=' "$env_file")" "ORBIT_DOMAIN_SUFFIX=omega"
check "another serving address is replaced" "$(grep '^ORBIT_SERVING_ADDRESS=' "$env_file")" "ORBIT_SERVING_ADDRESS=10.232.2.11"
check "another WireGuard subnet is replaced" "$(grep '^ORBIT_WIREGUARD_CIDR=' "$env_file")" "ORBIT_WIREGUARD_CIDR=10.232.2.0/24"
check "a missing key is made" "$(grep -c '^APP_KEY=base64:' "$env_file")" 1
exit "$fail"
