# shellcheck shell=bash
# Shared helpers for fixture-setup.sh and fixture-proof.sh. Source it; it runs nothing.
#
# Where the inner fleet is:
#   FIXTURE_CLONE    fan-out clone that holds the fleet (default omega-fixture). Empty: run inside a clone or base as root,
#                    where `incus exec gateway` reaches the inner Gateway directly.
#   FIXTURE_PROJECT  Incus project of the clone on the host (default orbit-instances-nested).
#
# Calls run from the registered serving guest. Request bodies travel on stdin.

set -euo pipefail

FIXTURE_CLONE=${FIXTURE_CLONE-omega-fixture}
FIXTURE_PROJECT=${FIXTURE_PROJECT:-orbit-instances-nested}

# Names the fixture uses. Override for another fleet layout.
FIXTURE_SLUG=${FIXTURE_SLUG:-fixture}
FIXTURE_REPO=${FIXTURE_REPO:-https://github.com/hardimpactdev/orbit-fixture-laravel-php}
FIXTURE_BRANCH=${FIXTURE_BRANCH:-main}
FIXTURE_DEV_NODE=${FIXTURE_DEV_NODE:-app-dev}
FIXTURE_PROD_NODE=${FIXTURE_PROD_NODE:-app-prod}
FIXTURE_DB_NODE=${FIXTURE_DB_NODE:-app-dev}
FIXTURE_DEV_DOMAIN=${FIXTURE_DEV_DOMAIN:-fixture-dev.omega}
FIXTURE_PROD_DOMAIN=${FIXTURE_PROD_DOMAIN:-fixture.omega}
FIXTURE_PROD_NAME=${FIXTURE_PROD_NAME:-production}

fx_log() { printf '[fixture] %s\n' "$*" >&2; }
fx_die() {
	printf '[fixture] FAIL: %s\n' "$*" >&2
	exit 1
}

# Runs a command in inner container $1 (gateway, app-dev, app-prod).
fx_inner() {
	local container=$1
	shift
	if [[ -n $FIXTURE_CLONE ]]; then
		incus exec --project "$FIXTURE_PROJECT" "$FIXTURE_CLONE" -- incus exec "$container" -- "$@"
	else
		incus exec "$container" -- "$@"
	fi
}

# fx_api METHOD PATH [JSON]: calls the inner Gateway's /api/v1 PATH. Prints the body; `fx_status` then prints the HTTP
# code (kept in a file, so it survives `$(fx_api ...)`).
FX_STATUS_FILE=$(mktemp)
trap 'rm -f "$FX_STATUS_FILE"' EXIT
fx_status() { cat "$FX_STATUS_FILE"; }
fx_api() {
	local method=$1 path=$2 body=${3:-} out
	# shellcheck disable=SC2016 # expanded inside the Gateway's container
	out=$(printf '%s' "$body" | fx_inner gateway bash -c '
		address=$(sed -n "s/^ORBIT_SERVING_ADDRESS=//p" /etc/orbit/gateway.env)
		listen=$(sed -n "s/^ORBIT_LISTEN=//p" /etc/orbit/gateway.env)
		[ -n "$address" ] && [ -n "$listen" ] || exit 1
		args=(-sS --noproxy "*" -X "$1" -w "\n%{http_code}")
		if [ "$3" = 1 ]; then args+=(-H "Content-Type: application/json" --data-binary @-); fi
		curl "${args[@]}" "http://$address:${listen##*:}/api/v1$2"' _ "$method" "$path" "${body:+1}") ||
		fx_die "$method $path: the inner Gateway did not answer"
	printf '%s' "${out##*$'\n'}" >"$FX_STATUS_FILE"
	printf '%s' "${out%$'\n'*}"
}

# fx_json EXPR: reads JSON on stdin and prints the Python expression EXPR over it (`d`). Strings print bare, the rest as
# JSON; None prints nothing.
fx_json() {
	python3 -c '
import json, sys
d = json.load(sys.stdin)
v = eval(sys.argv[1], {"d": d, "json": json})
if v is None: pass
elif isinstance(v, str): print(v)
else: print(json.dumps(v))' "$1"
}

# fx_wait JSON: follows the Operation in a 202 answer (or an Operation id) until it ends. Fails unless it succeeded.
# Prints the finished Operation.
fx_wait() {
	local id op status after label
	if [[ $1 == \{* ]]; then
		id=$(printf '%s' "$1" | fx_json 'd["data"].get("id") or d["data"]["operation"]["id"]')
	else
		id=$1
	fi
	label=${2:-operation $id}
	while :; do
		op=$(fx_api GET "/operations/$id")
		[[ $(fx_status) == 200 ]] || fx_die "$label: GET /operations/$id answered $(fx_status)"
		status=$(printf '%s' "$op" | fx_json 'd["data"]["status"]')
		after=$(printf '%s' "$op" | fx_json 'd["data"].get("poll_after_seconds")')
		[[ -n $after ]] || break
		sleep "$after"
	done
	if [[ $status != succeeded ]]; then
		fx_log "$label: $status: $(printf '%s' "$op" | fx_json 'd["data"].get("error")')"
		return 1
	fi
	printf '%s' "$op"
}

# fx_accepted LABEL JSON: waits for a 202 answer's Operation; a 200 answer is already done.
fx_accepted() {
	local label=$1 res=$2
	case $(fx_status) in
	200 | 201) fx_log "$label: unchanged" ;;
	202) fx_wait "$res" "$label" >/dev/null || fx_die "$label failed" ;;
	*) fx_die "$label: HTTP $(fx_status): $res" ;;
	esac
}

# The Instance of the fixture Project named $1, as JSON, or nothing.
fx_instance() {
	fx_api GET "/instances?project=$FIXTURE_SLUG&limit=100" |
		fx_json "next((i for i in d['data'] if i['name'] == '$1'), None)"
}
