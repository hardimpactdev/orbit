#!/usr/bin/env bash
# Creates Orbit's standing fixture Project on an inner fleet through the Gateway's API only, and brings it to its
# wanted state. Safe to run again: each step checks what exists and changes only what differs.
#
#   dev/fixture/fixture-setup.sh                          # the fleet in fan-out clone omega-fixture (run on its host)
#   FIXTURE_CLONE=omega-other dev/fixture/fixture-setup.sh
#   FIXTURE_CLONE= dev/fixture/fixture-setup.sh           # inside a clone or base, as root
#
# What it makes (names in fixture-lib.sh):
#   Project `fixture` (laravel-app, hardimpactdev/orbit-fixture-laravel-php, root public), its setup steps, dev deploy
#   steps and the Project processes `web` and `queue`; a PostgreSQL server on the database node when it has none; the
#   databases `fixture-dev` and `fixture-prod` (each with its own owner login); the websocket apps `fixture-dev` and
#   `fixture-prod`; the default Instance on app-dev at fixture-dev.omega and the production Instance on app-prod at
#   fixture.omega (instance:clone of the default, release containers), each with its own database and websocket app.
#   The default deploys the branch head; the production Instance gets its first release when it has none.
#
# Needs: app-dev with app-dev, database and websocket active; app-prod with app-prod active; the Gateway's domain suffix
# `omega` (ORBIT_DOMAIN_SUFFIX), so both domains are private Routes.

set -euo pipefail
# shellcheck source=fixture-lib.sh
. "$(dirname "$0")/fixture-lib.sh"

# ---- the fleet ----

role_active() { # NODE ROLE
	fx_api GET "/nodes/$1/roles" | fx_json "any(r['role'] == '$2' and r['status'] == 'active' for r in d['data'])"
}
for want in "$FIXTURE_DEV_NODE:app-dev" "$FIXTURE_DB_NODE:database" "$FIXTURE_DB_NODE:websocket" "$FIXTURE_PROD_NODE:app-prod"; do
	node=${want%%:*} role=${want#*:}
	[[ $(role_active "$node" "$role") == true ]] || fx_die "node $node has no active $role role (GET /nodes/$node/roles answered $(fx_status))"
done
fx_log "fleet: $FIXTURE_DEV_NODE (app-dev, database, websocket) and $FIXTURE_PROD_NODE (app-prod) are active"

# ---- database server, databases, websocket apps ----

server=$(fx_api GET "/database-servers?limit=100" |
	fx_json "next((s['slug'] for s in d['data'] if s['node'] == '$FIXTURE_DB_NODE'), None)")
if [[ -z $server ]]; then
	server="$FIXTURE_DB_NODE-pg"
	res=$(fx_api POST /database-servers "{\"slug\":\"$server\",\"node\":\"$FIXTURE_DB_NODE\"}")
	fx_accepted "database server $server" "$res"
else
	state=$(fx_api GET "/database-servers/$server" | fx_json 'd["data"]["status"]')
	if [[ $state != active ]]; then
		# A failed server is made again by the same create (Orbit's retry).
		res=$(fx_api POST /database-servers "{\"slug\":\"$server\",\"node\":\"$FIXTURE_DB_NODE\"}")
		fx_accepted "database server $server (was $state)" "$res"
	fi
fi
fx_log "database server: $server"

for env in dev prod; do
	slug="$FIXTURE_SLUG-$env"
	shown=$(fx_api GET "/database-connections/$slug")
	case $(fx_status) in
	200)
		state=$(printf '%s' "$shown" | fx_json 'd["data"]["status"]')
		[[ $state == active ]] || fx_die "database $slug is $state; destroy it (DELETE /database-connections/$slug) and run again"
		;;
	404) fx_accepted "database $slug" "$(fx_api POST /database-connections "{\"slug\":\"$slug\",\"server\":\"$server\"}")" ;;
	*) fx_die "GET /database-connections/$slug answered $(fx_status)" ;;
	esac
	fx_api GET "/websocket-apps/$slug" >/dev/null
	case $(fx_status) in
	200) ;;
	404) fx_accepted "websocket app $slug" "$(fx_api POST /websocket-apps "{\"name\":\"$slug\"}")" ;;
	*) fx_die "GET /websocket-apps/$slug answered $(fx_status)" ;;
	esac
	fx_log "database and websocket app: $slug"
done

# ---- the Project ----

res=$(fx_api POST /projects "$(
	python3 -c 'import json,sys; print(json.dumps({"slug": sys.argv[1], "type": "laravel-app", "name": "Orbit fixture",
		"repository_url": sys.argv[2], "root": "public", "default_branch": sys.argv[3]}))' \
		"$FIXTURE_SLUG" "$FIXTURE_REPO" "$FIXTURE_BRANCH"
)")
[[ $(fx_status) == 200 || $(fx_status) == 201 ]] || fx_die "project $FIXTURE_SLUG: HTTP $(fx_status): $res"
fx_log "project $FIXTURE_SLUG"

# STEPS_PATH NAME COMMAND TIMEOUT INPUT: one named step, created or brought to these values. Steps keep their order.
step() {
	local path=$1 name=$2 command=$3 timeout=$4 input=$5 body current
	body=$(python3 -c 'import json,sys; print(json.dumps({"command": sys.argv[1], "timeout_seconds": int(sys.argv[2]), "inputs": [sys.argv[3]]}))' \
		"$command" "$timeout" "$input")
	current=$(fx_api GET "$path" | fx_json "next(({'command': s['command'], 'timeout_seconds': s['timeout_seconds'], 'inputs': s['inputs']} for s in d['data'] if s['name'] == '$name'), None)")
	if [[ -z $current ]]; then
		fx_api POST "$path" "$(printf '%s' "$body" | fx_json "dict(d, name='$name')")" >/dev/null
		[[ $(fx_status) == 200 || $(fx_status) == 201 ]] || fx_die "create step $name at $path: HTTP $(fx_status)"
		fx_log "step $name: created"
	elif [[ $(printf '%s' "$current" | fx_json 'json.dumps(d, sort_keys=True)' 2>/dev/null || true) != "$(printf '%s' "$body" | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin), sort_keys=True))')" ]]; then
		fx_api PATCH "$path/$name" "$body" >/dev/null
		[[ $(fx_status) == 200 ]] || fx_die "update step $name at $path: HTTP $(fx_status)"
		fx_log "step $name: updated"
	fi
}
COMPOSER='composer install --no-interaction --prefer-dist --no-progress'
MIGRATE='php artisan migrate --force --no-interaction'
# Setup steps run at instance:create; the production Instance builds with its own deploy steps (below).
step "/projects/$FIXTURE_SLUG/setup-steps" composer "$COMPOSER" 300 composer.lock
step "/projects/$FIXTURE_SLUG/setup-steps" migrate "$MIGRATE" 120 database/migrations
# Dev deploy steps run when the default deploys a new commit, each only when its input changed.
step "/projects/$FIXTURE_SLUG/dev-deploy-steps" composer "$COMPOSER" 300 composer.lock
step "/projects/$FIXTURE_SLUG/dev-deploy-steps" migrate "$MIGRATE" 120 database/migrations

# NAME COMMAND...: a Project process in development and production, created or brought to this command.
process() {
	local name=$1 body current
	shift
	body=$(python3 -c 'import json,sys; print(json.dumps({"name": sys.argv[1], "environments": ["development", "production"],
		"spec": {"runtime": "systemd", "command": sys.argv[2:]}}))' "$name" "$@")
	# The list leaves the command out; the record by its id has it.
	local id
	id=$(fx_api GET "/projects/$FIXTURE_SLUG/processes" | fx_json "next((p['id'] for p in d['data'] if p['name'] == '$name'), None)")
	current=
	[[ -z $id ]] || current=$(fx_api GET "/projects/$FIXTURE_SLUG/processes/$id")
	if [[ -n $id && $(fx_status) == 200 ]]; then
		current=$(printf '%s' "$current" | fx_json "{'command': d['data']['spec']['command'], 'environments': d['data']['environments']}")
	else
		current=
	fi
	if [[ -z $current ]]; then
		fx_api POST "/projects/$FIXTURE_SLUG/processes" "$body" >/dev/null
		[[ $(fx_status) == 201 ]] || fx_die "create Project process $name: HTTP $(fx_status)"
		fx_log "Project process $name: created"
	elif [[ $current != "$(printf '%s' "$body" | fx_json "{'command': d['spec']['command'], 'environments': d['environments']}")" ]]; then
		fx_api PUT "/projects/$FIXTURE_SLUG/processes/$id" "$body" >/dev/null
		[[ $(fx_status) == 200 ]] || fx_die "update Project process $name: HTTP $(fx_status)"
		fx_log "Project process $name: updated (Instances take it at their next deploy)"
	fi
}
# `web`: a second web server, run as a Process (Orbit's FrankenPHP serves the Route).
process web /bin/sh -c 'exec php artisan serve --host=127.0.0.1 --port=8000 --no-reload'
# `queue`: migrates first, so an Instance migrates the database an attach gives it (the attach restarts its units).
process queue /bin/sh -c 'php artisan migrate --force --no-interaction --isolated && exec php artisan queue:work --sleep=1 --tries=3 --max-time=3600'

# ---- Instances ----

# NAME: waits while the Instance is creating; fails unless it is active. Prints its id.
settled() {
	local i status
	while :; do
		i=$(fx_instance "$1")
		[[ -n $i ]] || return 0
		status=$(printf '%s' "$i" | fx_json 'd["status"]')
		[[ $status == creating ]] || break
		sleep 3
	done
	[[ $status == active ]] || fx_die "Instance $1 is $status; destroy it (DELETE /instances/<id>) and run again"
	printf '%s' "$i" | fx_json 'd["id"]'
}

dev=$(settled default)
if [[ -z $dev ]]; then
	res=$(fx_api POST /instances "{\"project\":\"$FIXTURE_SLUG\",\"node\":\"$FIXTURE_DEV_NODE\",\"name\":\"default\",\"domain\":\"$FIXTURE_DEV_DOMAIN\"}")
	fx_accepted "instance:create default on $FIXTURE_DEV_NODE" "$res"
	dev=$(settled default)
else
	# The default follows its branch head; a deploy at the head ends early.
	fx_accepted "instance:deploy default" "$(fx_api POST "/instances/$dev/deploy" '{}')"
fi
fx_log "default Instance $dev at https://$FIXTURE_DEV_DOMAIN"

attach() { # INSTANCE SUFFIX
	fx_accepted "instance:database:add $1 $FIXTURE_SLUG-$2" "$(fx_api PUT "/instances/$1/database-connections/$FIXTURE_SLUG-$2" '{}')"
	fx_accepted "instance:websocket:add $1 $FIXTURE_SLUG-$2" "$(fx_api PUT "/instances/$1/websocket-apps/$FIXTURE_SLUG-$2")"
}
attach "$dev" dev

prod=$(settled "$FIXTURE_PROD_NAME")
if [[ -z $prod ]]; then
	res=$(fx_api POST "/instances/$dev/clone" "{\"node\":\"$FIXTURE_PROD_NODE\",\"name\":\"$FIXTURE_PROD_NAME\",\"domain\":\"$FIXTURE_PROD_DOMAIN\"}")
	fx_accepted "instance:clone $dev to $FIXTURE_PROD_NODE" "$res"
	prod=$(settled "$FIXTURE_PROD_NAME")
fi
attach "$prod" prod
# A production release builds with the Instance's own deploy steps.
deploy_step() { # NAME COMMAND TIMEOUT
	local body
	body=$(python3 -c 'import json,sys; print(json.dumps({"name": sys.argv[1], "command": sys.argv[2], "timeout_seconds": int(sys.argv[3]), "phase": "before_activation"}))' "$1" "$2" "$3")
	if [[ -z $(fx_api GET "/instances/$prod/deploy-steps" | fx_json "next((s['name'] for s in d['data'] if s['name'] == '$1'), None)") ]]; then
		fx_api POST "/instances/$prod/deploy-steps" "$body" >/dev/null
		[[ $(fx_status) == 201 ]] || fx_die "create deploy step $1: HTTP $(fx_status)"
		fx_log "deploy step $1: created"
	fi
}
deploy_step composer "$COMPOSER" 300
deploy_step migrate "$MIGRATE" 120
live=$(fx_api GET "/instances/$prod" | fx_json 'd["data"].get("release", {}).get("live")')
if [[ -z $live ]]; then
	fx_accepted "instance:deploy $FIXTURE_PROD_NAME (first release)" "$(fx_api POST "/instances/$prod/deploy" '{}')"
	live=$(fx_api GET "/instances/$prod" | fx_json 'd["data"]["release"]["live"]')
fi
fx_log "production Instance $prod at https://$FIXTURE_PROD_DOMAIN, live $live"

for domain in "$FIXTURE_DEV_DOMAIN" "$FIXTURE_PROD_DOMAIN"; do
	publication=$(fx_api GET "/routes?limit=100" | fx_json "next((r['publication'] for r in d['data'] if r['domain'] == '$domain'), None)")
	[[ $publication == private ]] || fx_die "Route $domain is ${publication:-missing}, not private: set ORBIT_DOMAIN_SUFFIX=omega for the Gateway"
done
fx_log "ready: run dev/fixture/fixture-proof.sh"
