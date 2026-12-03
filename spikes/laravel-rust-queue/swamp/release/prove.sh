#!/usr/bin/env bash
# Run inside a clean Linux runtime with only the release files mounted.
set -euo pipefail

artifact=$(realpath -- "${1:?pass the Rust Gateway artifact directory}")
mapfile -t binaries < <(compgen -G "$artifact/orbit-gateway-rust-*-linux-x86_64")
[[ ${#binaries[@]} == 1 ]]
binary=${binaries[0]##*/}
version=${binary#orbit-gateway-rust-}
version=${version%-linux-x86_64}
[[ "$version" =~ ^0\.[1-9][0-9]*\.0$ ]]
(
    cd "$artifact"
    sha256sum -- "$binary" rust-gateway-version.json | cmp - SHA256SUMS
)
scratch=$(mktemp -d)
pid=
cleanup() {
    if [[ -n "$pid" ]]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
    rm -rf -- "$scratch"
}
trap cleanup EXIT
cd "$scratch"
install -m 0755 "$artifact/$binary" ./gateway
test "$(env -i ./gateway --version)" = "orbit-gateway-laravel-rust-queue $version"
touch gateway.sqlite

env -i APP_ENV=testing SPIKE_HTTP_PORT=18400 ./gateway serve > serve.log 2>&1 &
pid=$!
response=
for ((attempt=0; attempt<50; attempt++)); do
    if response=$(timeout 2 bash -c '
        exec 3<>/dev/tcp/127.0.0.1/18400
        printf "GET /api/v1/operations/invalid HTTP/1.1\r\nHost: 127.0.0.1:18400\r\nAccept: application/json\r\nConnection: close\r\n\r\n" >&3
        cat <&3
    ' 2>/dev/null); then
        break
    fi
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.1
done
if [[ "$response" != "HTTP/1.1 404 "* || "$response" != *'"http.404"'* ]]; then
    cat serve.log >&2
    printf 'Unexpected response: %s\n' "$response" >&2
    exit 1
fi
printf 'Rust Gateway %s verified on a clean runtime\n' "$version"
