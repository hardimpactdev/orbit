# Builds the Instance image, as Orbit's instance-image.yml does: a build container from the stock Ubuntu image runs the
# prepare script, stops, and is published under `<stable>-<digest>`, a digest of the whole definition, so a changed
# definition is a new image. The stable alias, which Instance creates use, then points at it.
# The build container has no DNS of its own, like every Instance container. It reaches the package archive through the
# egress proxy that the project's default profile gives every `incus exec` session (ORBIT_INSTANCE_PROXY); the proxy
# resolves the names.
# No image carries the runtime: development and production containers mount the node's runtime folder read-only.
# The prepare script installs the Fleet Root CA; its SHA-256 is part of the digest too, so a new root is a new image.
# Args: project stable-alias stock prepare-script fleet-root-sha256.
# Prints `changed` or `unchanged`.
set -eu
project=$1 stable=$2 stock=$3 prepare=$4 fleet_root=${5:-}
alias="$stable-$(printf '%s\n%s\n%s' "$stock" "$prepare" "$fleet_root" | sha256sum | cut -c1-12)"
changed=unchanged
fingerprint() { incus image info "$1" --project "$project" 2>/dev/null | awk '/^Fingerprint:/ { print $2 }'; }
if [ -z "$(fingerprint "$alias")" ]; then
	build="$alias-build"
	in_build() { incus exec --project "$project" "$build" --env DEBIAN_FRONTEND=noninteractive -- "$@"; }
	fail() {
		echo "$1" >&2
		incus delete --force --project "$project" "$build" >/dev/null 2>&1 || true
		exit 1
	}
	incus delete --force --project "$project" "$build" >/dev/null 2>&1 || true
	incus launch --project "$project" "$stock" "$build" --config security.idmap.isolated=true >/dev/null
	# The stock image starts its network a moment after the container: read the package index until the proxy answers.
	i=0
	until out=$(in_build apt-get update -q 2>&1); do
		i=$((i + 1))
		if [ "$i" -ge 30 ]; then
			fail "the image build container cannot read the package index through its proxy: $(printf '%s\n' "$out" | tail -n 3)"
		fi
		sleep 2
	done
	in_build sh -c "$prepare" >/dev/null || fail "the image prepare script failed"
	incus stop --project "$project" "$build" >/dev/null
	# The build container has booted, so it holds a machine-id, and every container of the image would share it. systemd
	# mounts that id read-only over /etc/machine-id until systemd-machine-id-commit.service writes it to disk, and on a busy
	# node the commit can time out, so the file is emptied on the stopped container's disk, never from inside. An empty
	# file makes each container write its own at its first start; a missing file would make that start a systemd first
	# boot, which resets the units to their presets.
	incus file push --project "$project" --uid 0 --gid 0 --mode 0444 - "$build/etc/machine-id" </dev/null >/dev/null ||
		fail "the image build container's machine-id could not be emptied"
	incus publish --project "$project" "$build" --alias "$alias" >/dev/null
	incus delete --force --project "$project" "$build" >/dev/null
	changed=changed
fi
current=$(fingerprint "$alias")
previous=$(fingerprint "$stable")
if [ "$previous" != "$current" ]; then
	# The stable alias moves in one request, so an Instance create never finds it missing. Only a missing alias is
	# created.
	if [ -n "$previous" ]; then
		incus query -X PUT "/1.0/images/aliases/$stable?project=$project" \
			--data "{\"target\": \"$current\", \"description\": \"\"}" >/dev/null
	else
		incus image alias create --project "$project" "$stable" "$current"
	fi
	changed=changed
fi
echo "$changed"
