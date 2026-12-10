# Unpacks one static PHP build (PHP CLI and FrankenPHP) at <root>/php/<patch>. A folder that exists is complete: the
# build unpacks under a staging name and is renamed last. The agent checks the build before it links php/<minor> to it.
# Args: root patch archive. Prints `changed` or `unchanged`.
set -eu
root=$1 patch=$2 archive=$3

dir="$root/php/$patch"
if [ -d "$dir" ]; then
	echo unchanged
	exit 0
fi
stage="$root/php/.$patch.stage"
rm -rf "$stage"
mkdir -p "$stage"
tar -xzf "$archive" -C "$stage" --no-same-owner
for bin in php frankenphp; do
	if [ ! -f "$stage/bin/$bin" ] || [ ! -x "$stage/bin/$bin" ]; then
		echo "PHP $patch has no executable $bin" >&2
		rm -rf "$stage"
		exit 1
	fi
done
if [ "$(id -u)" -eq 0 ]; then
	chown -R root:root "$stage"
fi
chmod -R go-w,a+rX "$stage"
mv "$stage" "$dir"
echo changed
