# Builds the shared tools of the runtime folder, each in a folder named by its version:
#   <root>/composer/<version>/composer.phar
#   <root>/node/<version>/{bin/node,bin/npm,bin/npx,lib,...}
#   <root>/vp/<version>/{vp,vp-install-lock.yaml}
#   <root>/vite-plus/<vp-home-id>, the read-only Vite+ home
# A folder that exists is complete: each builds under a staging name and is renamed last, and the Vite+ home writes
# `.complete` last. The Vite+ home is `vp`'s own setup from the pinned release archive: it installs `vite-plus` from the
# archive's vp-install-lock.yaml with the pnpm version the binary pins, run by the pinned Node, which is also the
# home's default. Once the home runs, its bundled Node becomes a link to <root>/node/<version> when the two are the
# same files, so the node keeps one unpacked Node.
# Args: root composer-version composer-phar node-version node-archive vp-version vp-archive vp-home-id.
# Prints `changed` or `unchanged`.
set -eu
root=$1 composer_version=$2 composer=$3 node_version=$4 node_archive=$5
vp_version=$6 vp_archive=$7 vp_home_id=$8
changed=0

fix_owner() {
	if [ "$(id -u)" -eq 0 ]; then
		chown -R root:root "$1"
	fi
}

# Makes an empty staging folder `$stage` beside the folder $1.
stage_for() {
	mkdir -p "$(dirname "$1")"
	stage="$(dirname "$1")/.$(basename "$1").stage"
	rm -rf "$stage"
	mkdir -p "$stage"
}

publish() {
	fix_owner "$stage"
	chmod -R go-w,a+rX "$stage"
	mv "$stage" "$1"
	changed=1
}

fail() {
	echo "$1" >&2
	rm -rf "$stage"
	exit 1
}

composer_dir="$root/composer/$composer_version"
if [ ! -d "$composer_dir" ]; then
	stage_for "$composer_dir"
	install -m 0755 "$composer" "$stage/composer.phar"
	publish "$composer_dir"
fi

node_dir="$root/node/$node_version"
if [ ! -d "$node_dir" ]; then
	stage_for "$node_dir"
	tar -xJf "$node_archive" -C "$stage" --strip-components=1 --no-same-owner
	for bin in node npm npx; do
		[ -f "$stage/bin/$bin" ] && [ -x "$stage/bin/$bin" ] || fail "Node $node_version has no executable $bin"
	done
	publish "$node_dir"
fi

vp_dir="$root/vp/$vp_version"
if [ ! -d "$vp_dir" ]; then
	stage_for "$vp_dir"
	tar -xzf "$vp_archive" -C "$stage" --no-same-owner
	[ -f "$stage/vp" ] && [ -x "$stage/vp" ] || fail "the vp $vp_version archive has no executable vp"
	publish "$vp_dir"
fi

vp_home="$root/vite-plus/$vp_home_id"

# Runs `vp` with the Vite+ home and a scratch HOME, so its setup writes nothing outside the home.
vp_in_home() {
	HOME="$scratch" VP_HOME="$vp_home" VP_NO_UPDATE_CHECK=1 CI=1 PATH=/usr/bin:/bin "$@"
}

home_node() {
	(cd "$vp_home" && vp_in_home "$vp_home/bin/vp" env exec node --version)
}

home_fail() {
	echo "$1" >&2
	rm -rf "$vp_home" "$scratch"
	exit 1
}

if [ ! -f "$vp_home/.complete" ]; then
	rm -rf "$vp_home"
	scratch=$(mktemp -d)
	bundled="$vp_home/js_runtime/node/$node_version"
	mkdir -p "$bundled"
	tar -xJf "$node_archive" -C "$bundled" --strip-components=1 --no-same-owner
	vp_in_home env VP_SETUP_NODE_VERSION="$node_version" VP_SELF_SETUP_NO_MODIFY_PATH=1 VP_SELF_SETUP_SHELL=sh \
		"$vp_dir/vp" >/dev/null
	vp_in_home "$vp_home/bin/vp" env default "$node_version" >/dev/null
	got=$(home_node)
	[ "$got" = "v$node_version" ] || home_fail "the Vite+ home runs Node $got, not v$node_version"
	if [ ! -f "$vp_home/$vp_version/node_modules/vite-plus/package.json" ] ||
		[ "$(ls "$vp_home/js_runtime/node")" != "$node_version" ]; then
		home_fail "the Vite+ home is not vite-plus $vp_version on Node $node_version alone"
	fi
	# One unpacked Node: the home's bundled Node links to the shared one when setup left it as unpacked.
	if diff -rq --no-dereference "$bundled" "$node_dir" >/dev/null 2>&1; then
		rm -rf "$bundled"
		ln -s "../../../../node/$node_version" "$bundled"
		got=$(home_node)
		[ "$got" = "v$node_version" ] || home_fail "the Vite+ home runs Node $got through the shared Node"
	fi
	rm -rf "$scratch"
	fix_owner "$vp_home"
	chmod -R u+rwX,go+rX,go-w "$vp_home"
	: > "$vp_home/.complete"
	chmod 0644 "$vp_home/.complete"
	changed=1
fi

if [ "$changed" -eq 1 ]; then
	echo changed
else
	echo unchanged
fi
