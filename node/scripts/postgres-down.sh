# Removes the PostgreSQL server container. Its data volume stays unless purge is `true`.
# Args: name volume purge. Prints `changed` or `unchanged`.
set -eu
name=$1 volume=$2 purge=$3
changed=unchanged
if command -v docker >/dev/null 2>&1; then
	if docker container inspect "$name" >/dev/null 2>&1; then
		docker rm --force "$name" >/dev/null
		changed=changed
	fi
	if [ "$purge" = true ] && docker volume inspect "$volume" >/dev/null 2>&1; then
		docker volume rm "$volume" >/dev/null
		changed=changed
	fi
fi
echo "$changed"
