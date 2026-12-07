# Builds the Instance image, as Orbit's instance-image.yml does: a build container from the stock Ubuntu image runs the
# prepare script, stops, and is published under `<stable>-<digest>`, a digest of the whole definition, so a changed
# definition is a new image. The stable alias, which Instance creates use, then points at it.
# Args: project stable-alias stock prepare-script. Prints `changed` or `unchanged`.
set -eu
project=$1 stable=$2 stock=$3 prepare=$4
alias="$stable-$(printf '%s\n%s' "$stock" "$prepare" | sha256sum | cut -c1-12)"
changed=unchanged
fingerprint() { incus image info "$1" --project "$project" 2>/dev/null | awk '/^Fingerprint:/ { print $2 }'; }
if [ -z "$(fingerprint "$alias")" ]; then
	build="$alias-build"
	in_build() { incus exec --project "$project" "$build" -- "$@"; }
	incus delete --force --project "$project" "$build" >/dev/null 2>&1 || true
	incus launch --project "$project" "$stock" "$build" --config security.idmap.isolated=true >/dev/null
	# The stock image needs its network before apt can run.
	i=0
	until in_build sh -c 'getent hosts archive.ubuntu.com' >/dev/null 2>&1; do
		i=$((i + 1))
		if [ "$i" -ge 120 ]; then
			echo "the image build container has no network" >&2
			incus delete --force --project "$project" "$build" >/dev/null 2>&1 || true
			exit 1
		fi
		sleep 1
	done
	if ! in_build sh -c "$prepare" >/dev/null; then
		echo "the image prepare script failed" >&2
		incus delete --force --project "$project" "$build" >/dev/null 2>&1 || true
		exit 1
	fi
	incus stop --project "$project" "$build" >/dev/null
	incus publish --project "$project" "$build" --alias "$alias" >/dev/null
	incus delete --force --project "$project" "$build" >/dev/null
	changed=changed
fi
current=$(fingerprint "$alias")
if [ "$(fingerprint "$stable")" != "$current" ]; then
	incus image alias delete --project "$project" "$stable" >/dev/null 2>&1 || true
	incus image alias create --project "$project" "$stable" "$current"
	changed=changed
fi
echo "$changed"
