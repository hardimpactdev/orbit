#!/usr/bin/env bash
# Proves Orbit's standing fixture Project (made by fixture-setup.sh) on an inner fleet, through the Gateway's API and the
# Instances' own Routes.
#
#   dev/fixture/fixture-proof.sh              # both Instances in fan-out clone omega-fixture (run on its host)
#   dev/fixture/fixture-proof.sh --release    # also a production deploy of the branch head and a rollback, each proven
#   FIXTURE_CLONE= dev/fixture/fixture-proof.sh   # inside a clone or base, as root
#
# For the default Instance (fixture-dev.omega, app-dev) and the production Instance (fixture.omega, app-prod):
#   - the Instance is active, and its Processes `web` and `queue` are active (process:list);
#   - fixture-check.py, run in the inner `gateway` container: the Route answers /up and / over TLS (each node's Caddy
#     CA), /fixture/status names the Instance's own PostgreSQL database and websocket app and a running `web` Process,
#     a Pusher client subscribes on Reverb (the registry's listener and CA), and a queued job writes its row and
#     broadcasts the event the client hears;
#   - the two Instances use different databases and different websocket apps.
# --release: deploys the branch head to the production Instance (or, when the head is already live or retained, rolls
# back), proves it, rolls back, and proves it again; each step checks the live commit the Gateway reads back.
#
# Prints each check as a JSON line, then `PASS` or `FAIL`. Exit 0 only when every check passed.

set -euo pipefail
# shellcheck source=fixture-lib.sh
. "$(dirname "$0")/fixture-lib.sh"

release=false
case ${1:-} in
--release) release=true ;;
'') ;;
*) fx_die "usage: $0 [--release]" ;;
esac

failures=0
note() { # CHECK OK DETAIL
	printf '{"check": "%s", "ok": %s, "detail": %s}\n' "$1" "$2" "$3"
	[[ $2 == true ]] || failures=$((failures + 1))
}

# The Caddy local authority's root certificate of a node (public, under the agent's lib folder): it signs every private
# Route the node serves and, on a websocket node, Reverb's listener for Instances.
route_ca() {
	# shellcheck disable=SC2016 # expanded on the node
	fx_inner "$1" sh -c 'f=$(find /var/lib -maxdepth 6 -path "*/caddy/pki/authorities/local/root.crt" 2>/dev/null | head -1); [ -n "$f" ] && cat "$f"'
}

# LABEL INSTANCE_NAME DOMAIN SLUG: every check of one Instance; SLUG names its database and its websocket app.
prove() {
	local label=$1 name=$2 domain=$3 slug=$4 app=$4 listener i id node status address database app_json app_id key registry input procs
	i=$(fx_instance "$name")
	[[ -n $i ]] || {
		note "$label.instance" false "\"Instance $name is missing: run fixture-setup.sh\""
		return
	}
	id=$(printf '%s' "$i" | fx_json 'd["id"]')
	node=$(printf '%s' "$i" | fx_json 'd["node"]')
	status=$(printf '%s' "$i" | fx_json 'd["status"]')
	note "$label.instance" "$([[ $status == active ]] && echo true || echo false)" \
		"$(printf '%s' "$i" | fx_json '{"id": d["id"], "node": d["node"], "status": d["status"], "kind": d.get("kind"), "release": d.get("release")}')"

	procs=$(fx_api GET "/processes?target_type=instance&target_id=$id&limit=100" |
		fx_json '{p["name"]: [p["status"], p.get("runtime_status")] for p in d["data"]}')
	note "$label.processes" "$(printf '%s' "$procs" | fx_json 'str(all(n in d and d[n][0] == "active" for n in ("web", "queue"))).lower()')" "$procs"

	address=$(fx_api GET "/nodes/$node" | fx_json 'd["data"]["host"]')
	database=$(fx_api GET "/database-connections/$slug" | fx_json 'd["data"]["database"]')
	app_json=$(fx_api GET "/websocket-apps/$app")
	app_id=$(printf '%s' "$app_json" | fx_json 'd["data"]["app_id"]')
	key=$(printf '%s' "$app_json" | fx_json 'd["data"]["key"]')
	registry=$(fx_api GET /websocket-registry)
	# The listener an Instance uses: its own node when that serves Reverb, else the first websocket node by name.
	listener=$(printf '%s' "$registry" |
		fx_json "next((r['node'] for r in d['data']['nodes'] if r['node'] == '$node'), d['data']['nodes'][0]['node'] if d['data']['nodes'] else None)")
	[[ -n $listener ]] || fx_die "no websocket node has applied the registry"
	input=$(
		ROUTE_CA=$(route_ca "$node") REVERB_CA=$(route_ca "$listener") REGISTRY=$registry python3 -c '
import json, os, sys
label, domain, node, address, database, app_id, key, suffix = sys.argv[1:9]
records = json.loads(os.environ["REGISTRY"])["data"]["nodes"]
r = next((x for x in records if x["node"] == node), records[0])
print(json.dumps({"label": label, "domain": domain, "address": address, "port": 443, "route_ca": os.environ["ROUTE_CA"],
    "reverb": {"host": "reverb." + suffix, "address": r["address"], "port": 8443, "ca": os.environ["REVERB_CA"], "key": key},
    "expect": {"database": database, "app_id": app_id}}))' \
			"$label" "$domain" "$node" "$address" "$database" "$app_id" "$key" "${FIXTURE_DEV_DOMAIN##*.}"
	)
	if ! printf '%s' "$input" | fx_inner gateway python3 -I -c "$(cat "$(dirname "$0")/fixture-check.py")"; then
		failures=$((failures + 1))
	fi
	printf '%s\n' "$database $app_id" >>"$seen"
}

seen=$(mktemp)
trap 'rm -f "$seen" "$FX_STATUS_FILE"' EXIT

prove_both() {
	: >"$seen"
	prove dev default "$FIXTURE_DEV_DOMAIN" "$FIXTURE_SLUG-dev"
	prove prod "$FIXTURE_PROD_NAME" "$FIXTURE_PROD_DOMAIN" "$FIXTURE_SLUG-prod"
	local distinct
	distinct=$(awk '{d[$1]; a[$2]} END {print (length(d) == 2 && length(a) == 2) ? "true" : "false"}' "$seen")
	note "own-resources" "$distinct" "\"each Instance has its own database and websocket app\""
}

# The production Instance's live and old commits, as the Gateway read them back.
release_of() { fx_instance "$FIXTURE_PROD_NAME" | fx_json 'd.get("release") or {}'; }

# A release action on the production Instance: deploy COMMIT or rollback. Checks the live commit afterwards.
release_step() { # deploy COMMIT | rollback
	local prod res want
	prod=$(fx_instance "$FIXTURE_PROD_NAME" | fx_json 'd["id"]')
	if [[ $1 == deploy ]]; then
		res=$(fx_api POST "/instances/$prod/deploy" "{\"commit\":\"$2\"}")
		want=$2
	else
		want=$(release_of | fx_json 'd.get("old")')
		res=$(fx_api POST "/instances/$prod/rollback")
	fi
	[[ $(fx_status) == 202 ]] || {
		note "release.$1" false "$(printf '%s' "$res" | fx_json 'json.dumps(d.get("error"))' 2>/dev/null || echo null)"
		return 1
	}
	local started=$SECONDS op
	if op=$(fx_wait "$res" "instance:$1"); then
		local live
		live=$(release_of | fx_json 'd.get("live")')
		note "release.$1" "$([[ $live == "$want" ]] && echo true || echo false)" \
			"{\"live\": \"$live\", \"want\": \"$want\", \"seconds\": $((SECONDS - started)), \"phases\": $(printf '%s' "$op" | fx_json 'list((d["data"].get("result") or {}).get("phases", {}))')}"
	else
		note "release.$1" false "\"the Operation failed\""
		return 1
	fi
}

prove_both

if $release; then
	head=$(git ls-remote "$FIXTURE_REPO" "refs/heads/$FIXTURE_BRANCH" | cut -f1)
	[[ -n $head ]] || fx_die "cannot read the head of $FIXTURE_REPO $FIXTURE_BRANCH"
	rel=$(release_of)
	live=$(printf '%s' "$rel" | fx_json 'd.get("live")')
	old=$(printf '%s' "$rel" | fx_json 'd.get("old")')
	fx_log "release: head $head, live $live, old ${old:-none}"
	if [[ $head != "$live" && $head != "$old" ]]; then
		# The default deploys the head first, so the production Instance's mirror and the Project agree on it.
		dev=$(fx_instance default | fx_json 'd["id"]')
		fx_accepted "instance:deploy default to the head" "$(fx_api POST "/instances/$dev/deploy" "{\"commit\":\"$head\"}")"
		release_step deploy "$head" && prove_both
	elif [[ -n $old ]]; then
		release_step rollback && prove_both
	else
		note release.deploy false "\"the head $head is live and nothing is retained: push a new fixture commit\""
	fi
	if [[ -n $(release_of | fx_json 'd.get("old")') ]]; then
		release_step rollback && prove_both
	fi
fi

if ((failures == 0)); then
	echo PASS
else
	echo "FAIL ($failures)"
	exit 1
fi
