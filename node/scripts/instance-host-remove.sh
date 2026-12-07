# Removes a container host's Incus project (its images and profile with it) once it holds no container, and the bridge
# once no other project's container or profile uses it, with the ufw rules instance-host.sh made for it (comment
# `<bridge>-<what>`). The pool and the Incus packages stay: an operator made a ZFS pool, and apt packages stay as with every role.
# Args: project bridge. Prints `changed` or `unchanged`.
set -eu
project=$1 bridge=$2
changed=unchanged
if ! command -v incus >/dev/null 2>&1; then
	echo unchanged
	exit 0
fi
if incus project show "$project" >/dev/null 2>&1; then
	if [ -n "$(incus list --project "$project" --format csv --columns n)" ]; then
		echo "instance.host_busy: Incus project $project still holds Instance containers; destroy the Instances first" >&2
		exit 1
	fi
	for image in $(incus image list --project "$project" --format csv --columns f); do
		incus image delete --project "$project" "$image"
	done
	# The default profile cannot be deleted; emptying it lets the project go.
	printf 'config: {}\ndevices: {}\n' | incus profile edit default --project "$project"
	incus project delete "$project"
	changed=changed
fi
if incus network show "$bridge" >/dev/null 2>&1 && incus network show "$bridge" | grep -qx 'used_by: \[\]'; then
	incus network delete "$bridge"
	changed=changed
fi
if ! incus network show "$bridge" >/dev/null 2>&1 && command -v ufw >/dev/null 2>&1; then
	# Highest number first, so the numbers left still match.
	for n in $(ufw status numbered | sed -n "s/^\[ *\([0-9]*\)\].* # $bridge-[a-z-]*\$/\1/p" | sort -rn); do
		ufw --force delete "$n" >/dev/null
		changed=changed
	done
fi
echo "$changed"
