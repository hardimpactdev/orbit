# Refuses a container host's removal before any part of the role goes: while its Incus project holds a container, or while
# something other than the project's own images and profiles uses a pool that carries the role's owner key
# (`<owner>=true`). It changes nothing. Args: project pool owner. Prints `unchanged`, or fails with `instance.host_busy`.
set -eu
project=$1 pool=$2 owner=$3
if ! command -v incus >/dev/null 2>&1; then
	echo unchanged
	exit 0
fi
if incus project show "$project" >/dev/null 2>&1 &&
	[ -n "$(incus list --project "$project" --format csv --columns n)" ]; then
	echo "instance.host_busy: Incus project $project still holds Instance containers; destroy the Instances first" >&2
	exit 1
fi
if incus storage show "$pool" >/dev/null 2>&1 && [ "$(incus storage get "$pool" "$owner")" = true ]; then
	# The project's images and profiles go with the project; anything else keeps the pool.
	other=$(incus storage show "$pool" |
		awk '/^used_by:/ { u = 1; next } /^[^ -]/ { u = 0 } u && /^- / { print $2 }' |
		grep -v -e "^/1\.0/images/[^?]*?project=$project\$" -e "^/1\.0/profiles/[^?]*?project=$project\$" || true)
	if [ -n "$other" ]; then
		echo "instance.host_busy: Incus pool $pool is still in use; remove what uses it first" >&2
		exit 1
	fi
fi
echo unchanged
