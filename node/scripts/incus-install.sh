# Installs Incus from Orbit's pinned packages on a node without it, as Orbit's incus-install.yml does. A node that already
# has the daemon's package (`incus-base`) keeps the Incus it runs: this never upgrades or downgrades it.
# Args: incus-base.deb incus-client.deb. Prints `changed` or `unchanged`.
set -eu
base=$1 client=$2
if [ "$(dpkg-query --show --showformat '${db:Status-Status}' incus-base 2>/dev/null || true)" = installed ]; then
	echo unchanged
	exit 0
fi
export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=l
apt-get -o DPkg::Lock::Timeout=300 update -q >/dev/null
apt-get -o DPkg::Lock::Timeout=300 install --yes -q --no-install-recommends --no-remove -- "$base" "$client" >/dev/null
echo changed
