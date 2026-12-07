# Removes a container host's Incus project (its images and profile with it) once it holds no container, and the bridge
# once no other project's container or profile uses it, with the ufw rules instance-host.sh made for it (comment
# `<bridge>-<what>`). The pool goes when it carries the role's owner key (`<owner>=true`), with its `<folder>/pool` and the
# folder itself, unless the folder is a mount; a pool the role owns that something still uses refuses. An operator's pool and the Incus packages stay,
# as apt packages do with every role.
# Args: project bridge pool owner folder. Prints `changed` or `unchanged`.
set -eu
project=$1 bridge=$2 pool=$3 owner=$4 folder=$5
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
if incus storage show "$pool" >/dev/null 2>&1 && [ "$(incus storage get "$pool" "$owner")" = true ]; then
	if ! incus storage show "$pool" | grep -qx 'used_by: \[\]'; then
		echo "instance.host_busy: Incus pool $pool is still in use; remove what uses it first" >&2
		exit 1
	fi
	incus storage delete "$pool"
	changed=changed
	# The pool lived in `<folder>/pool`, which goes with it. The folder goes too, unless it is a mount the node provides.
	if [ -d "$folder/pool" ]; then
		rmdir "$folder/pool"
	fi
	if [ -d "$folder" ] && ! mountpoint -q "$folder"; then
		rmdir "$folder"
	fi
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
