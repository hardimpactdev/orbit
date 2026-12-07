# Downloads one pinned artifact to the cache and checks its SHA-256. A cached file that matches is kept.
# Args: url sha256 dest. Prints `changed` or `unchanged`.
set -eu
url=$1 sha=$2 dest=$3
if [ -f "$dest" ] && echo "$sha  $dest" | sha256sum -c --status; then
	echo unchanged
	exit 0
fi
mkdir -p "$(dirname "$dest")"
curl -fsSL --retry 3 -o "$dest.part" "$url"
if ! echo "$sha  $dest.part" | sha256sum -c --status; then
	rm -f "$dest.part"
	echo "checksum mismatch for $url" >&2
	exit 1
fi
mv "$dest.part" "$dest"
echo changed
