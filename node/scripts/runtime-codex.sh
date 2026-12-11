# Unpacks one official Codex CLI release at <root>/codex/<version>/codex. A folder that exists is complete: the release
# unpacks under a staging name, runs once to prove its version, and is renamed last.
# Args: root version archive. Prints `changed` or `unchanged`.
set -eu
root=$1 version=$2 archive=$3

dir="$root/codex/$version"
if [ -d "$dir" ]; then
	echo unchanged
	exit 0
fi
stage="$root/codex/.$version.stage"
# Codex writes helper links into its home on every start: the version check gets a scratch one, never the release's.
scratch=$(mktemp -d)
fail() {
	echo "$1" >&2
	rm -rf "$stage" "$scratch"
	exit 1
}
rm -rf "$stage"
mkdir -p "$stage/.unpack"
tar -xzf "$archive" -C "$stage/.unpack" --no-same-owner
# The release holds one binary named by its target.
set -- "$stage"/.unpack/codex-x86_64-unknown-linux-musl
[ -f "$1" ] || fail "the Codex $version archive has no codex-x86_64-unknown-linux-musl"
install -m 0755 "$1" "$stage/codex"
rm -rf "$stage/.unpack"
got=$(HOME="$scratch" CODEX_HOME="$scratch" "$stage/codex" --version 2>/dev/null) || fail "Codex $version does not run"
[ "$got" = "codex-cli $version" ] || fail "the Codex $version archive holds $got"
rm -rf "$scratch"
if [ "$(id -u)" -eq 0 ]; then
	chown -R root:root "$stage"
fi
chmod -R go-w,a+rX "$stage"
mv "$stage" "$dir"
echo changed
