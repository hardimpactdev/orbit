#!/bin/sh
set -eu

output=$1
if ! command -v zpool >/dev/null 2>&1 || [ ! -c "${2:-/dev/zfs}" ]; then
    rm -f -- "$output"
    exit 0
fi

temporary=$(mktemp "${output}.XXXXXX")
trap 'rm -f -- "$temporary"' EXIT
if ! zpool list -Hp -o name,size,alloc > "$temporary"; then
    rm -f -- "$output"
    exit 1
fi

samples=$(mktemp "${output}.XXXXXX")
trap 'rm -f -- "$temporary" "$samples"' EXIT
if ! awk -F '\t' '
    NF != 3 || $1 !~ /^[A-Za-z][A-Za-z0-9_.:-]*$/ ||
        $2 !~ /^[0-9]+$/ || $3 !~ /^[0-9]+$/ || $2 == 0 || seen[$1]++ { exit 1 }
    {
        printf "orbit_zfs_pool_size_bytes{pool=\"%s\"} %s\n", $1, $2
        printf "orbit_zfs_pool_allocated_bytes{pool=\"%s\"} %s\n", $1, $3
    }
' "$temporary" > "$samples"; then
    rm -f -- "$output"
    exit 1
fi

chmod 0644 "$samples"
mv -fT -- "$samples" "$output"
