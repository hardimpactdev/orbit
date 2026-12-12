# Unpacks one official Claude Code release at <root>/claude/<version>/claude. A folder that exists is complete: the
# release unpacks under a staging name, runs once to prove its version, and is renamed last.
# The archive is npm's platform package for Linux x64 (glibc); its one executable is `package/claude`. No npm runs.
# Args: root version archive. Prints `changed` or `unchanged`.
set -eu
root=$1 version=$2 archive=$3

dir="$root/claude/$version"
if [ -d "$dir" ]; then
	echo unchanged
	exit 0
fi
stage="$root/claude/.$version.stage"
# The version check gets a scratch home and configuration folder, so it writes nothing into the release.
scratch=$(mktemp -d)
fail() {
	echo "$1" >&2
	rm -rf "$stage" "$scratch"
	exit 1
}
rm -rf "$stage"
mkdir -p "$stage/.unpack"
tar -xzf "$archive" -C "$stage/.unpack" --no-same-owner
set -- "$stage"/.unpack/package/claude
[ -f "$1" ] || fail "the Claude Code $version archive has no package/claude"
install -m 0755 "$1" "$stage/claude"
rm -rf "$stage/.unpack"
got=$(HOME="$scratch" CLAUDE_CONFIG_DIR="$scratch" DISABLE_AUTOUPDATER=1 "$stage/claude" --version 2>/dev/null) ||
	fail "Claude Code $version does not run"
[ "$got" = "$version (Claude Code)" ] || fail "the Claude Code $version archive holds $got"
rm -rf "$scratch"
if [ "$(id -u)" -eq 0 ]; then
	chown -R root:root "$stage"
fi
chmod -R go-w,a+rX "$stage"
mv "$stage" "$dir"
echo changed
