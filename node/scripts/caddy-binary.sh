# Takes the caddy binary out of Caddy's pinned Debian package without installing the package, so the node's own
# caddy.service (of another Orbit) stays untouched. Args: deb dest. Prints `changed` or `unchanged`.
set -eu
deb=$1 dest=$2
if [ -x "$dest" ]; then
	echo unchanged
	exit 0
fi
mkdir -p "$(dirname "$dest")"
dpkg-deb --fsys-tarfile "$deb" | tar -xO ./usr/bin/caddy > "$dest.part"
chmod 0755 "$dest.part"
mv "$dest.part" "$dest"
echo changed
