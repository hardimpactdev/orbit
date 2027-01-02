#!/usr/bin/env bash
# Tests of what the base keeps in its inner fleet: the inner guests' limits (inner-setup.sh limits), the inner
# hub.env (HUB_ENV_SH in fanout-common.sh), the stop of the inner guests, and the base's records.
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

# A new guest's mounts: every guest runs the agent from the base's one folder, and only the gateway the runtime.
mounts() { # mounts <name> <kind>: the disk devices inner-setup.sh gives a new guest from the base's folders
  (
    eval "$(sed -n '/^mk() {/,/^}$/p' "$HERE/inner-setup.sh")"
    incus() {
      case "$1 ${2:-}" in
        "info "*) return 1 ;;
        "config set") [ "$4" != cloud-init.user-data ] || cat >/dev/null ;;
        "config device") case "$*" in *source=/srv/orbit-*) echo "${*:4}" ;; esac ;;
      esac
    }
    PROXY=http://10.232.2.1:3128 NOPROXY=localhost PUB=key
    mk "$1" 10.232.2.12 2 5GiB 5GiB "$2" | grep '^[a-z-]* [a-z]* disk'
  )
}
for guest in "gateway gw" "app-dev app" "app-prod app"; do
  read -r name kind <<<"$guest"
  want="$name agent disk source=/srv/orbit-agent path=/opt/orbit-agent readonly=true shift=false"
  [ "$kind" = app ] || want+=$'\n'"$name runtime disk source=/srv/orbit-runtime path=/opt/orbit-runtime readonly=true shift=false"
  check "$name mounts the shared folders read-only" "$(mounts "$name" "$kind")" "$want"
done

# A fresh Hub guest enables NATS and the Hub only: orbit-bus.service comes with the first build that has an orbit-bus.
bootstrap=$(sed -n '/^bootstrap_hub() {/,/^GW$/p' "$HERE/inner-setup.sh")
check "a fresh Hub guest enables its units" "$(grep '^systemctl enable' <<<"$bootstrap")" "systemctl enable --quiet nats-server.service orbit-hub.service"
check "no unit of a fresh Hub guest starts the bus" "$(grep -cE '^(Wants|Requires)=.*orbit-bus' <<<"$bootstrap")" 0
# A fresh Hub and one that a publish brings up to date name the same origin, at the port the Hub listens on.
check "a fresh Hub guest has the fleet's origin" "$(grep '^ORBIT_HUB_URL=' <<<"$bootstrap") $(grep '^ORBIT_LISTEN=' <<<"$bootstrap")" \
  "ORBIT_HUB_URL=$(FANOUT_HOST=beast PROG=t bash -c '. "$1/fanout-common.sh"; printf %s "$INNER_HUB_URL"' t "$HERE") ORBIT_LISTEN=0.0.0.0:8080"
# The Hub's address is where bus-config has the bus listen: the guest's own on the fleet's network, never a wildcard.
check "the bus's address is the Hub guest's own" "$(grep -c '^ORBIT_SERVING_ADDRESS=10.232.2.11$' <<<"$bootstrap") $(grep -c '^GUESTS="[a-z]* 10.232.2.11 ' "$HERE/inner-setup.sh")" "1 1"
check "no device opens a guest to the outside" "$(grep -cE 'config device add .* proxy' "$HERE/inner-setup.sh")" 0

# After a converge the builds nothing uses go. One that stays only warns: the fleet is proved.
converge_with() { # converge_with <exit of collect>
  FANOUT_HOST=beast PROG=t bash -c '. "$1/fanout-common.sh"; cx() { echo "$*"; case "$3" in collect) return "$rc" ;; esac; }
    rc=$2; fleet_converge c' t "$HERE" "$1" 2>&1
}
steps="c /usr/local/sbin/fanout-fleet converge"$'\n'"c /usr/local/sbin/orbit-runtime-refresh collect"
out=$(converge_with 0); check "a converge ends with the collection" "$?:$out" "0:$steps"
out=$(converge_with 1); check "a build that stays only warns" "$?:$out" "0:$steps"$'\n'"[t] WARNING: c keeps a previous build"

# The hub.env step, with a fake systemctl that records the restart.
printf '#!/bin/sh\necho "$*" >>"%s/systemctl.log"\n' "$stub" >"$stub/systemctl"; chmod +x "$stub/systemctl"
env_sh=$(FANOUT_HOST=beast PROG=t bash -c '. "$1/fanout-common.sh"; printf %s "$HUB_ENV_SH"' t "$HERE")
env_file=$stub/hub.env
gw_env() { env PATH="$stub:$PATH" sh -c "$env_sh" env "$env_file" test gateway 10.232.2.11 10.232.2.0/24 wss://10.232.2.11:8443 /etc/nats/ws.pem http://10.232.2.11:8080 2>&1; }

printf 'APP_KEY=base64:k\n' >"$env_file"
gw_env >/dev/null
check "the suffix is added" "$(grep -c '^ORBIT_DOMAIN_SUFFIX=test$' "$env_file")" 1
check "the Hub serving node is added" "$(grep '^ORBIT_SERVING_NODE=' "$env_file")" "ORBIT_SERVING_NODE=gateway"
check "the Hub serving address is added" "$(grep '^ORBIT_SERVING_ADDRESS=' "$env_file")" "ORBIT_SERVING_ADDRESS=10.232.2.11"
check "the inner WireGuard subnet is added" "$(grep '^ORBIT_WIREGUARD_CIDR=' "$env_file")" "ORBIT_WIREGUARD_CIDR=10.232.2.0/24"
check "the realtime WSS URL is added" "$(grep '^ORBIT_REALTIME_URL=' "$env_file")" "ORBIT_REALTIME_URL=wss://10.232.2.11:8443"
check "the NATS WS PEM path is added" "$(grep '^ORBIT_NATS_WS_PEM=' "$env_file")" "ORBIT_NATS_WS_PEM=/etc/nats/ws.pem"
check "the Hub's HTTP origin is added" "$(grep '^ORBIT_HUB_URL=' "$env_file")" "ORBIT_HUB_URL=http://10.232.2.11:8080"
check "the key is kept" "$(grep -c '^APP_KEY=base64:k$' "$env_file")" 1
check "the Hub restarts after a change" "$(cat "$stub/systemctl.log")" "try-restart orbit-hub"
rm "$stub/systemctl.log"
check "a second run prints nothing" "$(gw_env)" ""
check "a second run restarts nothing" "$(cat "$stub/systemctl.log" 2>/dev/null)" ""
printf 'ORBIT_DOMAIN_SUFFIX=orbit\nORBIT_SERVING_ADDRESS=10.232.2.99\nORBIT_WIREGUARD_CIDR=10.44.0.0/24\nORBIT_HUB_URL=http://10.232.2.99:8080\n' >"$env_file"
gw_env >/dev/null
check "another suffix is replaced" "$(grep '^ORBIT_DOMAIN_SUFFIX=' "$env_file")" "ORBIT_DOMAIN_SUFFIX=test"
check "another serving address is replaced" "$(grep '^ORBIT_SERVING_ADDRESS=' "$env_file")" "ORBIT_SERVING_ADDRESS=10.232.2.11"
check "another WireGuard subnet is replaced" "$(grep '^ORBIT_WIREGUARD_CIDR=' "$env_file")" "ORBIT_WIREGUARD_CIDR=10.232.2.0/24"
check "another origin is replaced" "$(grep '^ORBIT_HUB_URL=' "$env_file")" "ORBIT_HUB_URL=http://10.232.2.11:8080"
check "a missing key is made" "$(grep -c '^APP_KEY=base64:' "$env_file")" 1
rm -f "$stub/systemctl.log"
printf 'ORBIT_TOKEN=old\n' >>"$env_file"
check "a stale bearer token is reported without its value" "$(gw_env)" "ORBIT_TOKEN removed from $env_file"
check "a stale bearer token is removed" "$(grep -c '^ORBIT_TOKEN=' "$env_file")" 0
check "the Hub restarts after the token is removed" "$(cat "$stub/systemctl.log")" "try-restart orbit-hub"

# The hub.db step: a database the schema migration cannot adopt moves aside, any other stays.
printf '#!/bin/sh\ntrue\n' >"$stub/chown"; chmod +x "$stub/chown"
db_sh=$(FANOUT_HOST=beast PROG=t bash -c '. "$1/fanout-common.sh"; printf %s "$HUB_DB_SH"' t "$HERE")
state=$stub/state
gw_db() { env PATH="$stub:$PATH" sh -c "$db_sh" db "$state" 2>&1; }
make_db() { # make_db <migrations...|-> ("-" for no migrations table)
  rm -rf "$state"; mkdir -p "$state"
  python3 -I - "$state/hub.db" "$@" <<'PY'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
c.execute("create table nodes (name text)")
if sys.argv[2:] != ["-"]:
    c.execute("create table migrations (migration text)")
    c.executemany("insert into migrations values (?)", [(m,) for m in sys.argv[2:]])
c.commit()
PY
}
earlier() { for i in $(seq 1 "$1"); do printf 'earlier_%02d ' "$i"; done; }
moved() { [ -f "$state/hub.db" ] && echo kept || echo moved; }
rm -f "$stub/systemctl.log"
# shellcheck disable=SC2046
make_db $(earlier 28); gw_db >/dev/null
check "a part-way earlier chain moves aside" "$(moved)" moved
check "the Hub stops, and stays down without a database" "$(cat "$stub/systemctl.log")" "stop orbit-hub"
aside=("$state"/pre-schema-*/hub.db); check "the old database is kept aside" "${#aside[@]} $([ -f "${aside[0]}" ] && echo file)" "1 file"
make_db -; gw_db >/dev/null; check "a rusqlite database moves aside" "$(moved)" moved
make_db; gw_db >/dev/null; check "an empty migrations table moves aside" "$(moved)" moved
# shellcheck disable=SC2046
make_db $(earlier 40); check "a whole earlier chain is kept" "$(gw_db; moved)" kept
make_db 2026_12_07_000000_schema; check "a database on the schema migration is kept" "$(gw_db; moved)" kept
rm -rf "$state"; mkdir -p "$state"; check "no database is no change" "$(gw_db)" ""

# Stopping the inner guests: a failed list or a guest that stays up is an error, and Incus's own output never reaches it.
# The fake incus runs what `exec` sends into the container, where `incus` is this same fake: FAKE_STATES is the guest list.
box=$stub/box; mkdir -p "$box"
cat >"$box/incus" <<'S'
#!/usr/bin/env bash
[ "$1" != --project ] || shift 2
case "$1" in
  exec) while [ "$1" != -- ]; do shift; done; shift; exec "$@" ;;
  list)
    if [ "${2:-}" = '^c$' ]; then cat "$FAKE_BOX/outer"; exit 0; fi
    [ -z "${FAKE_LIST_FAILS:-}" ] || { echo "Error: token=synthetic-secret" >&2; exit 7; }
    printf '%b' "$FAKE_STATES" ;;
  stop)
    echo "$*" >>"$LOG"
    if [ "$2" = c ]; then echo STOPPED >"$FAKE_BOX/outer"; exit 0; fi
    [ -z "${FAKE_STOP_FAILS:-}" ] || { echo "token=synthetic-secret"; echo "Error: token=synthetic-secret" >&2; exit 9; } ;;
  *) echo "unexpected incus $*" >&2; exit 1 ;;
esac
S
chmod +x "$box/incus"
LOG=$stub/stop.log; export LOG
stop() { # stop <function>: run it on the fake container c
  : >"$LOG"; echo RUNNING >"$box/outer"
  env PATH="$box:$PATH" FAKE_BOX="$box" FAKE_STATES="${STATES-app-dev,RUNNING\napp-prod,STOPPED\nextra,FROZEN\n}" \
    FAKE_LIST_FAILS="${LIST_FAILS:-}" FAKE_STOP_FAILS="${STOP_FAILS:-}" FANOUT_HOST=beast PROG=t \
    bash -c '. "$1/fanout-common.sh"; "$2" c' t "$HERE" "$1" 2>&1
}
for fn in inner_stop_guests stop_clean; do
  case "$fn" in inner_stop_guests) wait=90 outer="" ;; *) wait=120 outer="stop c --timeout 180" ;; esac
  out=$(stop $fn); rc=$?
  check "$fn passes" "$rc:$out" "0:"
  check "$fn stops every guest that is not stopped" "$(cat "$LOG")" "stop --timeout $wait app-dev extra${outer:+$'\n'$outer}"
  STATES='app-dev,STOPPED\n' stop $fn >/dev/null; check "$fn passes with every guest stopped" "$?:$(cat "$LOG")" "0:$outer"
  STATES='' stop $fn >/dev/null; check "$fn passes without guests" "$?:$(cat "$LOG")" "0:$outer"
  out=$(LIST_FAILS=1 stop $fn); rc=$?
  check "$fn fails when the list fails, and stops nothing" "$rc:$(cat "$LOG")" "1:"
  check "$fn names the failed list without Incus's output" "$out" \
    "cannot list the inner guests (incus exit 7)"$'\n'"t: cannot stop the inner guests in c"
  out=$(STOP_FAILS=1 stop $fn); rc=$?
  check "$fn fails when a guest does not stop, before the container's stop" "$rc:$(cat "$LOG")" "1:stop --timeout $wait app-dev extra"
  check "$fn names the guests without Incus's output" "$out" \
    "cannot stop all of app-dev extra (incus exit 9)"$'\n'"t: cannot stop the inner guests in c"
done

# The base's records: both new ones carry the runtime, health, source and host, and an older manifest still loads.
records=$(FANOUT_HOST=beast PROG=t bash -c '. "$1/orbit-base.sh"
  now_utc() { echo now; }; inc() { cat; }
  WS_NEW=sha RUNTIME_ID=rid RUNTIME_COMMIT=rc TOOLING=tool HEALTH=ok SOURCE_NOTE=src
  manifest_extras; write_base_record base-1 | python3 -c "import json,sys; print(json.dumps(json.load(sys.stdin)))"' t "$HERE" 2>&1)
check "the manifest record" "$(sed -n 1p <<<"$records")" \
  '{"runtime_id": "rid", "runtime_commit": "rc", "tooling": "tool", "health": "ok", "source": "src"}'
check "the base's own record" "$(sed -n 2p <<<"$records")" \
  '{"snapshot": "base-1", "orbit_sha": "sha", "orbit_branch": "main", "created": "now", "runtime_id": "rid", "runtime_commit": "rc", "health": "ok", "source": "src", "host": "beast"}'
manifest=$stub/manifest; mkdir -p "$manifest"
state() { python3 "$HERE/fanout-state.py" "$1" "$manifest" "${@:2}" 2>&1; }
echo '{"base": "orbit-base", "newest": "base-old", "snapshots": [{"name": "base-old", "orbit_sha": "sha", "created": "2026-12-18T00:00:00Z",
  "runtime_id": "rid", "tooling": "tool", "inner_base": "2026-12-18T00:00:00Z", "health": "ok"}]}' >"$manifest/base.json"
out=$(state idle-check base-old sha tool); check "a manifest from before is current" "$?:$out" "0:"
state manifest-add orbit-base base-new sha main 2026-12-28T00:00:00Z "$(sed -n 1p <<<"$records")" >/dev/null
out=$(state idle-check base-new sha tool); check "a new record is current" "$?:$out" "0:"
check "the new record is the newest beside the old one" "$(state manifest-newest) $(state manifest-get base-old | grep -c '"base-old"')" "base-new 1"
out=$(state idle-check base-new other tool); check "a record behind the head is not current" "$?:$out" "1:orbit sha != head other"

# A used clone has no reset: a clean fleet is a new clone.
: >"$LOG"
out=$(env PATH="$box:$PATH" FANOUT_HOST=beast FANOUT_STATE="$manifest" bash "$HERE/orbit-clone.sh" reset orbit-x 2>&1); rc=$?
check "orbit-clone.sh refuses reset" "$rc:$(sed -n 1p <<<"$out"):$(grep -c 'reset' <<<"$out")" "1:Usage::0"
check "no script snapshots or restores inside the inner fleet" \
  "$(grep -nE '\b(cx|ig) .*snapshot|inner_(retake_base|reset|start|pool_)' "$HERE"/*.sh)" ""
exit "$fail"
