# Installs Incus from Orbit's pinned packages on a node without it, as Orbit's incus-install.yml does. A node that already
# has the daemon's package (`incus-base`) keeps the Incus it runs: this never upgrades or downgrades it.
# A node inside a container (a nested node) runs Incus without AppArmor, which cannot load a profile there, as Orbit's
# instance-fleet-node.yml does: the drop-in `nested-conf` sets INCUS_SECURITY_APPARMOR=false before Incus first starts,
# and a running Incus restarts to take it.
# Args: incus-base.deb incus-client.deb nested-conf. Prints `changed` or `unchanged`.
set -eu
base=$1 client=$2 nested_conf=$3
changed=unchanged
dropin=
if systemd-detect-virt --container --quiet; then
	want='[Service]
Environment=INCUS_SECURITY_APPARMOR=false'
	if [ "$(cat "$nested_conf" 2>/dev/null || true)" != "$want" ]; then
		mkdir -p "$(dirname "$nested_conf")"
		printf '%s\n' "$want" >"$nested_conf.new"
		chmod 0644 "$nested_conf.new"
		mv "$nested_conf.new" "$nested_conf"
		systemctl daemon-reload
		dropin=changed
		changed=changed
	fi
fi
if [ "$(dpkg-query --show --showformat '${db:Status-Status}' incus-base 2>/dev/null || true)" != installed ]; then
	export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=l
	apt-get -o DPkg::Lock::Timeout=300 update -q >/dev/null
	apt-get -o DPkg::Lock::Timeout=300 install --yes -q --no-install-recommends --no-remove -- "$base" "$client" >/dev/null
	changed=changed
elif [ -n "$dropin" ]; then
	# An Incus that started before the drop-in takes it now.
	systemctl try-restart incus.service
fi
echo "$changed"
