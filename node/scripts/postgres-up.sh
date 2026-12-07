# Runs the PostgreSQL server container, as Orbit runs a database server: the first start reads the root password from
# an env file (never an argument), and the container is then made again without it, so `docker inspect` never shows it.
# Args: name volume image port env-file. Prints `changed` or `unchanged`.
set -eu
name=$1 volume=$2 image=$3 port=$4 env_file=$5

run() {
	docker run --detach --name "$name" --restart unless-stopped \
		--publish "127.0.0.1:$port:5432" --volume "$volume:/var/lib/postgresql" "$@" "$image" postgres >/dev/null
}

ready() {
	i=0
	until docker exec "$name" pg_isready --quiet --host 127.0.0.1 --username postgres; do
		i=$((i + 1))
		if [ "$i" -ge 120 ]; then
			echo "$name did not become ready" >&2
			exit 1
		fi
		sleep 1
	done
}

holds_password() {
	docker container inspect --format '{{range .Config.Env}}{{println .}}{{end}}' "$name" | grep -q '^POSTGRES_PASSWORD='
}

changed=unchanged
if docker container inspect "$name" >/dev/null 2>&1 && holds_password; then
	docker rm --force "$name" >/dev/null
fi
if ! docker container inspect "$name" >/dev/null 2>&1; then
	docker volume create "$volume" >/dev/null
	run --env-file "$env_file"
	ready
	docker rm --force "$name" >/dev/null
	run
	changed=changed
elif [ "$(docker container inspect --format '{{.State.Running}}' "$name")" != true ]; then
	docker start "$name" >/dev/null
	changed=changed
fi
ready
echo "$changed"
