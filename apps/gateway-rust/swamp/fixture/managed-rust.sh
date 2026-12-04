#!/usr/bin/env bash
# The managed Rust Gateway topology of a release (swamp/ansible/files/gateway-web), inside the fixture's namespaces. Runs as
# root, started by holder.sh when FX_FIREWALL_PARITY_BACKEND=rust:
#
#   managed-rust.sh prepare <fixture>   what orbit-gateway-rust-install lays down on a Gateway, private to the fixture's mount
#                                       namespace: the orbit-gateway-listener account (a bind-mounted passwd and group, so
#                                       the instance gets no user), /usr/local/libexec/orbit-gateway-rust (the staged binary)
#                                       and /usr/local/libexec/orbit-gateway-rust-start.php (root, 0644), and the listener's
#                                       RuntimeDirectory.
#   managed-rust.sh listener <fixture>  orbit-gateway-rust.service: once the worker's ExecStartPost (`listener-config`, run by
#                                       firewall/parity-gateway) wrote the keyless manifest, `orbit-gateway-rust-start.php
#                                       serve` as orbit-gateway-listener, without a network, with /run a tmpfs that holds only
#                                       the unit's bind mounts: the manifest, the worker's public engine socket and the
#                                       Gateway database at /run/orbit-gateway-db.
#
# firewall/parity-gateway starts the worker (orbit-gateway-rust-worker.service) with the same start script, so the processes,
# their environments and sockets are the ones the release starts. Not reproduced: the unit's ProtectSystem, ProtectHome,
# RestrictAddressFamilies and sd_notify.
set -euo pipefail
cmd=$1 E=$2
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$E/env.sh"
LISTENER=orbit-gateway-listener
LIBEXEC=/usr/local/libexec
W=$E/run/orbit-gateway-rust-worker
L=$E/run/orbit-gateway-rust
[[ $E != /run/* ]] || { echo "managed-rust: the fixture folder may not be under /run (the listener's /run is a tmpfs)" >&2; exit 1; }

case $cmd in
prepare)
    # A system account of the fixture only, as orbit-gateway-rust-install's `useradd --system --user-group` makes it.
    if ! getent passwd "$LISTENER" >/dev/null; then
        mkdir -p "$E/etc"
        id=999
        while getent passwd "$id" >/dev/null || getent group "$id" >/dev/null; do
            id=$((id - 1))
            ((id >= 100)) || { echo "managed-rust: no free system id for $LISTENER" >&2; exit 1; }
        done
        cp /etc/passwd "$E/etc/passwd" && cp /etc/group "$E/etc/group"
        printf '%s:x:%d:%d::/nonexistent:/usr/sbin/nologin\n' "$LISTENER" "$id" "$id" >>"$E/etc/passwd"
        printf '%s:x:%d:\n' "$LISTENER" "$id" >>"$E/etc/group"
        chmod 0644 "$E/etc/passwd" "$E/etc/group"
        mount --bind "$E/etc/passwd" /etc/passwd
        mount --bind "$E/etc/group" /etc/group
    fi
    getent passwd "$LISTENER" >/dev/null
    # /usr/local/libexec as the release installs it. The instance's own entries stay reachable through symlinks.
    mkdir -p "$E/host-libexec"
    [[ -d $LIBEXEC ]] && mount --bind "$LIBEXEC" "$E/host-libexec"
    mkdir -p "$LIBEXEC"
    mount -t tmpfs -o mode=0755 tmpfs "$LIBEXEC"
    # A host that already runs a Rust Gateway release has its own orbit-gateway-rust*: the fixture's binary and start script
    # replace those names, so they are not linked through.
    for entry in "$E/host-libexec"/*; do
        [[ -e $entry ]] || continue
        case "${entry##*/}" in orbit-gateway-rust*) continue ;; esac
        ln -s "$entry" "$LIBEXEC/"
    done
    ln -sfn "$B" "$LIBEXEC/orbit-gateway-rust"
    install -o root -g root -m 0644 "$(dirname "$B")/php/swamp/ansible/files/gateway-web/orbit-gateway-rust-start.php" \
        "$LIBEXEC/orbit-gateway-rust-start.php"
    # The PHP web worker (the fixture's user) reaches the listener's socket through the ACL the listener grants it.
    install -d -o "$AGENT_UID" -g "$AGENT_GID" -m 0711 "$E/run"
    install -d -o "$LISTENER" -g "$LISTENER" -m 0700 "$L"
    ;;
listener)
    for _ in $(seq 1 600); do [[ -s $W/listener.json ]] && break; sleep 0.1; done
    [[ -s $W/listener.json ]] || { echo "managed-rust: no listener manifest from the worker" >&2; exit 1; }
    find "$L" -mindepth 1 -maxdepth 1 -type f -delete
    exec unshare --mount --net bash "$HERE/managed-rust.sh" sandbox "$E"
    ;;
sandbox)
    # The unit's mounts. Resolve the worker's staged links before its folder is covered.
    store=$(readlink -f "$W/store") wal=$(readlink -f "$W/store-wal") shm=$(readlink -f "$W/store-shm")
    engine=$(readlink -f "$W/public-engine.sock") manifest=$W/listener.json
    bind() { touch "$2" && mount --bind "$1" "$2" && { [[ ${3:-} != ro ]] || mount -o remount,bind,ro "$2"; }; }
    mount -t tmpfs -o mode=0755 tmpfs /run
    mkdir -p /run/orbit-gateway-db
    bind "$store" /run/orbit-gateway-db/gateway.sqlite
    bind "$wal" /run/orbit-gateway-db/gateway.sqlite-wal
    bind "$shm" /run/orbit-gateway-db/gateway.sqlite-shm
    # The manifest names the worker's runtime folder for the engine socket, as /run/orbit-gateway-rust-worker does in a release.
    # Keep the worker's folder reachable while a tmpfs covers it, so only the two files the unit mounts show through.
    mkdir /run/.worker
    mount --bind "$W" /run/.worker
    mount -t tmpfs -o mode=0755 tmpfs "$W"
    bind "/run/.worker/${manifest##*/}" "$W/listener.json" ro
    bind "/run/.worker/${engine##*/}" "$W/public-engine.sock" ro
    umount /run/.worker && rmdir /run/.worker
    umask 077
    cd /
    exec setpriv --reuid="$LISTENER" --regid="$LISTENER" --clear-groups --no-new-privs \
        env -i PATH="$PATH" php "$LIBEXEC/orbit-gateway-rust-start.php" serve "$W/listener.json"
    ;;
*) echo "managed-rust: unknown command $cmd" >&2; exit 1 ;;
esac
