#!/usr/bin/env bash
# Run once on the vpn node, as root, before the Omega agent's first vpn.converge there. Peers keep working only if the
# hub keeps its key: this copies the old hub key /etc/wireguard/orbit.key to /etc/wireguard/<prefix>.key (root, 0600).
# The key is never printed, piped or sent anywhere; it stays on this node. With ORBIT_NAME_PREFIX=orbit the file already
# has the right name and nothing changes. A target that exists with another key is refused (exit 3), so a key the Omega
# agent already made is never overwritten silently.
#
#   sudo dev/vpn-import/move-hub-key.sh <prefix>        # prefix: the agent's ORBIT_NAME_PREFIX
#
# The same applies to a peer that keeps its tunnel through the switch: run it there with the same prefix.

set -euo pipefail
umask 077

prefix=${1:?usage: move-hub-key.sh <prefix>}
[[ "$prefix" =~ ^[A-Za-z0-9_.-]{1,15}$ ]] || { echo "move-hub-key: the prefix must be a Linux interface name" >&2; exit 2; }
[ "$(id -u)" = 0 ] || { echo "move-hub-key: run as root" >&2; exit 2; }

dir=${WIREGUARD_DIR:-/etc/wireguard}
source="$dir/orbit.key"
target="$dir/$prefix.key"

[ -s "$source" ] || { echo "move-hub-key: $source is missing or empty" >&2; exit 3; }
if [ "$source" = "$target" ]; then
  chmod 600 "$target"
  echo "move-hub-key: $target is the hub key already"
  exit 0
fi
if [ -e "$target" ]; then
  if cmp -s "$source" "$target"; then
    echo "move-hub-key: $target holds the hub key already"
    exit 0
  fi
  echo "move-hub-key: $target holds another key; remove it first if the old hub key must win" >&2
  exit 3
fi
install -m 600 -o root -g root "$source" "$target"
echo "move-hub-key: copied the hub key to $target (root, 0600)"
