# Unpacks one official Codex CLI package at <root>/codex/<version>: `bin/codex` with the helpers it runs beside it
# (`bin/codex-code-mode-host`, `codex-path/rg`, `codex-resources/bwrap`) and `codex-package.json`. A folder that holds
# `codex-package.json` is complete: the package unpacks under a staging name, runs once to prove its version, and is
# renamed last. A folder without it holds an earlier install of the bare binary alone, which the package replaces; a
# Codex still running from it keeps its open binary.
# Args: root version archive. Prints `changed` or `unchanged`.
set -eu
root=$1 version=$2 archive=$3

dir="$root/codex/$version"
if [ -f "$dir/codex-package.json" ]; then
	echo unchanged
	exit 0
fi
stage="$root/codex/.$version.stage"
old="$root/codex/.$version.old"
# Codex writes helper links into its home on every start: the version check gets a scratch one, never the release's.
scratch=$(mktemp -d)
fail() {
	echo "$1" >&2
	rm -rf "$stage" "$scratch"
	exit 1
}
rm -rf "$stage" "$old"
mkdir -p "$stage"
tar -xzf "$archive" -C "$stage" --no-same-owner
for part in codex-package.json bin/codex bin/codex-code-mode-host; do
	[ -f "$stage/$part" ] || fail "the Codex $version package has no $part"
done
got=$(HOME="$scratch" CODEX_HOME="$scratch" "$stage/bin/codex" --version 2>/dev/null) || fail "Codex $version does not run"
[ "$got" = "codex-cli $version" ] || fail "the Codex $version package holds $got"
rm -rf "$scratch"
if [ "$(id -u)" -eq 0 ]; then
	chown -R root:root "$stage"
fi
chmod -R go-w,a+rX "$stage"
if [ -e "$dir" ]; then
	mv "$dir" "$old"
fi
mv "$stage" "$dir"
rm -rf "$old"
echo changed
