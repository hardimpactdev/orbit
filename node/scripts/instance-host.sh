# Prepares the Incus side of an Instance container host, as Orbit's instance-host.yml and task-container-host-prepare.yml do:
# the pool, the bridge, the Incus project with its restrictions, and the project's default profile.
#
# The pool: a node that runs inside a container (a nested node) gets a btrfs pool on the btrfs filesystem at
# `nested-pool-source`, as Orbit's Instance fleet Nodes do; every other node must already hold a ZFS or btrfs pool of that
# name, which its operator made (Orbit's rule for app-dev Nodes). A copy is then always a clone, never a file copy.
# A nested node mounts the shared runtime folder unshifted: an idmapped mount fails below the host.
#
# Every process a container session starts gets the runtime folder's PATH and, when the node names one, the HTTP proxy
# containers reach the internet through.
#
# On a node whose ufw is active (it denies incoming and routed traffic by default, as on a node shared with the running
# Orbit), the bridge's containers get DHCP and DNS from the bridge and their traffic is forwarded, with the ufw rules
# Orbit's task-container-host-prepare.yml makes for its container bridges. The rules carry the comment `<bridge>-<what>`.
#
# Args: project bridge pool nested-pool-source runtime-folder path proxy-or-empty. Prints `changed` or `unchanged`.
set -eu
project=$1 bridge=$2 pool=$3 nested_source=$4 runtime=$5 path=$6 proxy=$7
changed=unchanged
nested=false
if systemd-detect-virt --container --quiet; then
	nested=true
fi

if ! incus storage show "$pool" >/dev/null 2>&1; then
	if [ "$nested" != true ]; then
		echo "instance.host_unavailable: the node has no Incus pool $pool; create a ZFS pool named $pool first" >&2
		exit 1
	fi
	if [ "$(stat -f -c %T "$nested_source" 2>/dev/null || true)" != btrfs ]; then
		echo "instance.host_unavailable: $nested_source must be a btrfs filesystem for the pool of a nested node" >&2
		exit 1
	fi
	# As Orbit's inner pool (`/srv/inner-pool/pool`): a new path inside the mount, so Incus makes the subvolume itself and
	# never lists the mount's subvolumes, which an unprivileged nested node may not.
	incus storage create "$pool" btrfs source="$nested_source/pool" >/dev/null
	changed=changed
fi
driver=$(incus storage list --format csv --columns nD | awk -F, -v p="$pool" '$1 == p { print $2 }')
case "$driver" in
zfs | btrfs) ;;
*)
	echo "instance.pool_driver_unsupported: pool $pool uses $driver; Instances need zfs or btrfs" >&2
	exit 1
	;;
esac

if ! incus network show "$bridge" >/dev/null 2>&1; then
	# The first /24 of 10.253.0.0/16 that no address or route of the node touches; .1 is the bridge.
	used=$(ip -4 -o addr show; ip -4 route show)
	subnet=
	n=0
	while [ "$n" -le 254 ]; do
		if ! printf '%s\n' "$used" | grep -q "10\.253\.$n\."; then
			subnet=10.253.$n
			break
		fi
		n=$((n + 1))
	done
	if [ -z "$subnet" ]; then
		echo "instance.host_unavailable: no free /24 in 10.253.0.0/16 for $bridge" >&2
		exit 1
	fi
	incus network create "$bridge" --type=bridge "ipv4.address=$subnet.1/24" ipv4.nat=true ipv6.address=none >/dev/null
	changed=changed
fi

if command -v ufw >/dev/null 2>&1 && ufw status | grep -qx 'Status: active'; then
	address=$(incus network get "$bridge" ipv4.address)
	address=${address%/*}
	added=$(ufw show added)
	ufw_rule() {
		comment="$bridge-$1"
		shift
		if ! printf '%s\n' "$added" | grep -qF "comment '$comment'"; then
			ufw "$@" comment "$comment" >/dev/null
			changed=changed
		fi
	}
	ufw_rule dhcp allow in on "$bridge" proto udp from any port 68 to any port 67
	ufw_rule dns-udp allow in on "$bridge" to "$address" port 53 proto udp
	ufw_rule dns-tcp allow in on "$bridge" to "$address" port 53 proto tcp
	ufw_rule forward route allow in on "$bridge"
fi

if ! incus project show "$project" >/dev/null 2>&1; then
	incus project create "$project" -c features.images=true -c features.profiles=true -c features.networks=false >/dev/null
	changed=changed
fi
# Orbit's Instance restrictions: only this bridge, only isolated unprivileged containers, no VMs.
for setting in restricted=true "restricted.networks.access=$bridge" restricted.containers.privilege=isolated \
	restricted.devices.disk=allow restricted.devices.proxy=allow restricted.snapshots=allow limits.virtual-machines=0; do
	key=${setting%%=*} value=${setting#*=}
	if [ "$(incus project get "$project" "$key")" != "$value" ]; then
		incus project set "$project" "$key=$value"
		changed=changed
	fi
done

shift_folder=true
if [ "$nested" = true ]; then
	shift_folder=false
fi
proxy_env=
if [ -n "$proxy" ]; then
	for key in http_proxy https_proxy HTTP_PROXY HTTPS_PROXY; do
		proxy_env="$proxy_env
  environment.$key: $proxy"
	done
	proxy_env="$proxy_env
  environment.no_proxy: localhost,127.0.0.1
  environment.NO_PROXY: localhost,127.0.0.1"
fi
body="config:
  environment.PATH: $path$proxy_env
devices:
  root:
    type: disk
    path: /
    pool: $pool
  eth0:
    type: nic
    name: eth0
    network: $bridge
    security.port_isolation: \"true\"
  runtime:
    type: disk
    source: $runtime
    path: $runtime
    readonly: \"true\"
    shift: \"$shift_folder\""
digest=$(printf '%s' "$body" | sha256sum | cut -c1-12)
description="Orbit Instance profile $digest"
if ! incus profile show default --project "$project" | grep -qx "description: $description"; then
	printf 'description: %s\n%s\n' "$description" "$body" | incus profile edit default --project "$project"
	changed=changed
fi
echo "$changed"
