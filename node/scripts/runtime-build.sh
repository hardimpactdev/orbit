# Builds one version of the runtime folder:
#   <root>/<version>/{php/<php>,composer,node,vite-plus,vite-plus-home,bin/{composer,node,npm,npx,vp}}
# and the Vite+ home it links at <root>/vite-plus/<vp-home-id>. A version that exists with a complete Vite+ home is
# complete: the version is built under a staging name and renamed last, and the Vite+ home writes `.complete` last.
# The Vite+ home is `vp`'s own setup from the pinned release archive: it installs `vite-plus` from the archive's
# vp-install-lock.yaml with the pnpm version the binary pins, run by the pinned Node, which is also the home's default.
# Args: root version php-archive php-version composer-phar node-archive node-version vp-archive vp-version vp-home-id.
# Prints `changed` or `unchanged`.
set -eu
root=$1 version=$2 php_archive=$3 php_version=$4 composer=$5
node_archive=$6 node_version=$7 vp_archive=$8 vp_version=$9 vp_home_id=${10}

vp_home="$root/vite-plus/$vp_home_id"
if [ -d "$root/$version" ] && [ -f "$vp_home/.complete" ]; then
	echo unchanged
	exit 0
fi

fix_owner() {
	if [ "$(id -u)" -eq 0 ]; then
		chown -R root:root "$1"
	fi
}

# Runs `vp` with the Vite+ home and a scratch HOME, so its setup writes nothing outside the home.
vp_in_home() {
	HOME="$scratch" VP_HOME="$vp_home" VP_NO_UPDATE_CHECK=1 CI=1 PATH=/usr/bin:/bin "$@"
}

build_vp_home() {
	src_vp=$1
	rm -rf "$vp_home"
	scratch=$(mktemp -d)
	mkdir -p "$vp_home/js_runtime/node/$node_version"
	tar -xJf "$node_archive" -C "$vp_home/js_runtime/node/$node_version" --strip-components=1 --no-same-owner
	vp_in_home env VP_SETUP_NODE_VERSION="$node_version" VP_SELF_SETUP_NO_MODIFY_PATH=1 VP_SELF_SETUP_SHELL=sh \
		"$src_vp" >/dev/null
	vp_in_home "$vp_home/bin/vp" env default "$node_version" >/dev/null
	got=$(cd "$vp_home" && vp_in_home "$vp_home/bin/vp" env exec node --version)
	rm -rf "$scratch"
	if [ "$got" != "v$node_version" ]; then
		echo "the Vite+ home runs Node $got, not v$node_version" >&2
		rm -rf "$vp_home"
		exit 1
	fi
	if [ ! -f "$vp_home/$vp_version/node_modules/vite-plus/package.json" ] ||
		[ "$(ls "$vp_home/js_runtime/node")" != "$node_version" ]; then
		echo "the Vite+ home is not vite-plus $vp_version on Node $node_version alone" >&2
		rm -rf "$vp_home"
		exit 1
	fi
	fix_owner "$vp_home"
	chmod -R u+rwX,go+rX,go-w "$vp_home"
	: > "$vp_home/.complete"
	chmod 0644 "$vp_home/.complete"
}

if [ -d "$root/$version" ]; then
	build_vp_home "$root/$version/vite-plus/vp"
	echo changed
	exit 0
fi

stage="$root/.$version.stage"
rm -rf "$stage"
mkdir -p "$stage/bin" "$stage/php/$php_version" "$stage/composer" "$stage/node" "$stage/vite-plus"
tar -xzf "$php_archive" -C "$stage/php/$php_version" --no-same-owner
install -m 0755 "$composer" "$stage/composer/composer.phar"
ln -s ../composer/composer.phar "$stage/bin/composer"
tar -xJf "$node_archive" -C "$stage/node" --no-same-owner
node_dir="node-v$node_version-linux-x64"
ln -s "../node/$node_dir/bin/node" "$stage/bin/node"
ln -s "../node/$node_dir/bin/npm" "$stage/bin/npm"
ln -s "../node/$node_dir/bin/npx" "$stage/bin/npx"
tar -xzf "$vp_archive" -C "$stage/vite-plus" --no-same-owner
if [ ! -f "$vp_home/.complete" ]; then
	build_vp_home "$stage/vite-plus/vp"
fi
ln -s "$vp_home" "$stage/vite-plus-home"
ln -s ../vite-plus-home/bin/vp "$stage/bin/vp"
for bin in composer node npm npx vp; do
	if [ ! -f "$stage/bin/$bin" ] || [ ! -x "$stage/bin/$bin" ]; then
		echo "$bin is not an executable file in the runtime folder" >&2
		exit 1
	fi
done
fix_owner "$stage"
chmod -R go-w,a+rX "$stage"
mv "$stage" "$root/$version"
echo changed
