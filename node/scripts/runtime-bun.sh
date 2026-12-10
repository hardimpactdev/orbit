# Unpacks one official Bun release at <root>/bun/<patch>/bin/{bun,bunx}. A folder that exists is complete: the release
# unpacks under a staging name, runs once to prove its version, and is renamed last.
# Args: root patch zip. Prints `changed` or `unchanged`.
set -eu
root=$1 patch=$2 zip=$3

dir="$root/bun/$patch"
if [ -d "$dir" ]; then
	echo unchanged
	exit 0
fi
stage="$root/bun/.$patch.stage"
fail() {
	echo "$1" >&2
	rm -rf "$stage"
	exit 1
}
rm -rf "$stage"
mkdir -p "$stage/bin" "$stage/.unzip"
unzip -q "$zip" -d "$stage/.unzip"
# The release's one folder (bun-linux-x64 or bun-linux-x64-baseline) holds the binary.
set -- "$stage"/.unzip/bun-linux-x64*/bun
[ "$#" -eq 1 ] && [ -f "$1" ] || fail "the Bun $patch archive has no bun-linux-x64*/bun"
install -m 0755 "$1" "$stage/bin/bun"
rm -rf "$stage/.unzip"
# bunx is bun under another name.
ln -s bun "$stage/bin/bunx"
got=$("$stage/bin/bun" --version) || fail "Bun $patch does not run"
[ "$got" = "$patch" ] || fail "the Bun $patch archive holds Bun $got"
if [ "$(id -u)" -eq 0 ]; then
	chown -R root:root "$stage"
fi
chmod -R go-w,a+rX "$stage"
mv "$stage" "$dir"
echo changed
