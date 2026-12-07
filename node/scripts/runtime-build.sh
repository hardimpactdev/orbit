# Builds one version of a shared runtime folder: <root>/<version>/{php/<php>,composer,bin}. The static PHP build unpacks to
# php/<php>/bin/{php,frankenphp} and php/<php>/modules/. A version that exists is complete: it is built under a staging
# name and renamed last. With an agent binary (the development folder), the version also carries it as bin/orbit-agent,
# because the node's agent unit runs <root>/current/bin/orbit-agent.
# Args: root version php-archive php-version composer-phar agent-or-empty. Prints `changed` or `unchanged`.
set -eu
root=$1 version=$2 php_archive=$3 php_version=$4 composer=$5 agent=$6
if [ -d "$root/$version" ]; then
	echo unchanged
	exit 0
fi
stage="$root/.$version.stage"
rm -rf "$stage"
mkdir -p "$stage/bin" "$stage/php/$php_version" "$stage/composer"
tar -xzf "$php_archive" -C "$stage/php/$php_version"
install -m 0755 "$composer" "$stage/composer/composer.phar"
ln -s ../composer/composer.phar "$stage/bin/composer"
if [ -n "$agent" ]; then
	install -m 0755 "$agent" "$stage/bin/orbit-agent"
fi
chown -R root:root "$stage"
chmod -R go-w,a+rX "$stage"
mv "$stage" "$root/$version"
echo changed
