#!/usr/bin/env bash
# Sourced by the namespace launcher after it has mounted a private /run.
python3 registry.py analytics-images >registry.log 2>&1 &
registry=$!
dockerd --host="$DOCKER_HOST" --data-root="$base/data" --exec-root=/run/docker-exec --pidfile=/run/docker.pid \
    --storage-driver=vfs --exec-opt native.cgroupdriver=cgroupfs --bridge=none --iptables=false --ip6tables=false --ip-masq=false \
    >daemon.log 2>&1 &
daemon=$!
for attempt in {1..30}; do
    if docker version --format '{{.Server.Version}}' >/dev/null 2>&1; then break; fi
    sleep .5
done
for image in plausible postgres clickhouse; do
    tag=$(<"analytics-images/fixture/$image/tag")
    docker pull --quiet "127.0.0.1:5000/fixture/$image:$tag" >/dev/null
done
password=$(openssl rand -hex 24)
printf 'POSTGRES_PASSWORD=%s\n' "$password" >postgres.env
printf 'BASE_URL=https://analytics.orbit\nDATABASE_URL=postgres://postgres:%s@127.0.0.1:5432/plausible\nCLICKHOUSE_DATABASE_URL=http://127.0.0.1:8123/plausible_events_db\nSECRET_KEY_BASE=%s\nERL_FLAGS=+S 2:2\n' \
    "$password" "$(openssl rand -hex 48)" >plausible.env
unset password
docker run -d --name pg --network host --log-driver local --env-file postgres.env \
    127.0.0.1:5000/fixture/postgres:16-alpine >/dev/null
if ! timeout 50 bash -c 'until docker exec pg pg_isready -U postgres >/dev/null 2>&1; do sleep .5; done'; then
    printf 'analytics stack: postgres-not-ready\n' >&2
    docker inspect --format 'PostgreSQL {{.State.Status}} {{.State.ExitCode}}' pg >&2
    docker logs pg 2>&1 | grep -ioE 'permission denied|no space left|address already in use|could not create|could not open|no such file|not a directory|invalid permissions|ready to accept connections' | sort -u >&2 || true
    exit 1
fi
# The staged tar is extracted under umask 077. These public configs are read after ClickHouse drops root.
chmod 644 "$base"/analytics-clickhouse/*.xml
docker run -d --name clickhouse --network host --log-driver local \
    -e CLICKHOUSE_SKIP_USER_SETUP=1 \
    -v "$base/analytics-clickhouse/logs.xml:/etc/clickhouse-server/config.d/logs.xml:ro" \
    -v "$base/analytics-clickhouse/ipv4-only.xml:/etc/clickhouse-server/config.d/ipv4-only.xml:ro" \
    -v "$base/analytics-clickhouse/low-resources.xml:/etc/clickhouse-server/config.d/low-resources.xml:ro" \
    -v "$base/analytics-clickhouse/default-profile-low-resources-overrides.xml:/etc/clickhouse-server/users.d/default-profile-low-resources-overrides.xml:ro" \
    127.0.0.1:5000/fixture/clickhouse:24.12-alpine >/dev/null
if ! timeout 50 bash -c 'until curl --noproxy "*" -fs http://127.0.0.1:8123/ping >/dev/null; do sleep .5; done'; then
    printf 'analytics stack: clickhouse-not-ready\n' >&2
    docker inspect --format 'ClickHouse {{.State.Status}} {{.State.ExitCode}}' clickhouse >&2
    docker logs clickhouse 2>&1 | grep -ioE 'Code: [0-9]+|CANNOT_[A-Z_]+|Permission denied|Operation not permitted|not enough threads|Cannot allocate memory|Address family not supported|XMLException|DB::Exception|Too many open files|Poco::Exception|pthread_create|Resource temporarily unavailable|filesystem error|bad allocation' | sort -u >&2 || true
    docker cp clickhouse:/var/log/clickhouse-server/clickhouse-server.err.log - 2>/dev/null \
        | tar -xO 2>/dev/null \
        | grep -ioE 'Code: [0-9]+|CANNOT_[A-Z_]+|permission denied|not enough threads|cannot allocate memory|operation not permitted|address family not supported|no space left|not a directory' \
        | sort -u >&2 || true
    docker logs clickhouse 2>&1 | sed -nE 's/.*(Code: 1000[^[:cntrl:]]{0,180}).*/\1/p' | tail -3 >&2 || true
    exit 1
fi
image=ghcr.io/plausible/community-edition:v3.2.1
docker tag 127.0.0.1:5000/fixture/plausible:v3.2.1 "$image"
for phase in createdb migrate; do
    if ! docker run --rm --network host --log-driver none --env-file plausible.env --entrypoint /entrypoint.sh "$image" db "$phase" 2>&1 \
        | awk 'match($0, /DBConnection[.]ConnectionError|connection refused|timed out/) { print substr($0, RSTART, RLENGTH) }' >"plausible-$phase.log"; then
        printf 'analytics stack: plausible-%s-failed\n' "$phase" >&2
        cat "plausible-$phase.log" >&2
        exit 1
    fi
done
