# Builds one version of a shared runtime folder:
#   <root>/<version>/{php/<php>,composer,node,vite-plus,vite-plus-home,bin/{composer,node,npm,npx,vp}}
# and the Vite+ home it links at <root>/vite-plus/<vp-home-id> (Orbit's instance-folder.yml and
# instance-vite-plus-home.yml). A version that exists with a complete Vite+ home is complete: the version is
# built under a staging name and renamed last, and the Vite+ home writes `.complete` last.
# Args: root version php-archive php-version composer-phar node-archive node-version vp-archive vp-version vp-lock vp-home-id npm-cache.
# Prints `changed` or `unchanged`.
set -eu
root=$1 version=$2 php_archive=$3 php_version=$4 composer=$5
node_archive=$6 node_version=$7 vp_archive=$8 vp_version=$9
vp_lock=${10} vp_home_id=${11} npm_cache=${12}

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

build_vp_home() {
	src_vp=$1 src_bin=$2
	rm -rf "$vp_home"
	mkdir -p "$vp_home/bin" "$vp_home/node_modules" "$vp_home/recipe/runtime" "$vp_home/js_runtime/node/$node_version" "$npm_cache"
	install -m 0755 "$src_vp" "$vp_home/bin/vp"
	: > "$vp_home/bin/.vp-setup-complete"
	chmod 0644 "$vp_home/bin/.vp-setup-complete"
	printf '{"name":"orbit-recipe-vite-plus","version":"%s","private":true,"dependencies":{"vite-plus":"%s"}}\n' \
		"$vp_version" "$vp_version" > "$vp_home/recipe/runtime/package.json"
	chmod 0644 "$vp_home/recipe/runtime/package.json"
	cp "$vp_lock" "$vp_home/recipe/runtime/package-lock.json"
	chmod 0644 "$vp_home/recipe/runtime/package-lock.json"
	HOME="$npm_cache" \
		PATH="$src_bin:/usr/bin:/bin" \
		npm_config_cache="$npm_cache" \
		NODE_USE_ENV_PROXY=1 \
		"$src_bin/npm" ci --ignore-scripts --no-audit --no-fund --prefix "$vp_home/recipe/runtime" >/dev/null
	ln -s "$vp_home/recipe/runtime/node_modules/vite-plus" "$vp_home/node_modules/vite-plus"
	ln -s vp "$vp_home/bin/node"
	ln -s vp "$vp_home/bin/npm"
	ln -s vp "$vp_home/bin/npx"
	tar -xJf "$node_archive" -C "$vp_home/js_runtime/node/$node_version" --strip-components=1 --no-same-owner
	(
		cd "$vp_home"
		VP_HOME="$vp_home" VP_NO_UPDATE_CHECK=1 PATH="$vp_home/bin:$src_bin:/usr/bin:/bin" \
			"$vp_home/bin/vp" env default "$node_version" >/dev/null
	)
	got=$(
		cd "$vp_home"
		VP_HOME="$vp_home" VP_NO_UPDATE_CHECK=1 PATH="$vp_home/bin:$src_bin:/usr/bin:/bin" \
			"$vp_home/bin/vp" env exec node --version
	)
	if [ "$got" != "v$node_version" ]; then
		echo "the Vite+ home runs Node $got, not v$node_version" >&2
		rm -rf "$vp_home"
		exit 1
	fi
	fix_owner "$vp_home"
	chmod -R u+rwX,go+rX,go-w "$vp_home"
	: > "$vp_home/.complete"
	chmod 0644 "$vp_home/.complete"
}

if [ -d "$root/$version" ]; then
	build_vp_home "$root/$version/vite-plus/vp" "$root/$version/bin"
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
	build_vp_home "$stage/vite-plus/vp" "$stage/bin"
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
