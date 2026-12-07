# Masks the stock Debian squid.service unit before installing the squid package, so the stock
# configuration (which listens on every address) never starts. Leaves an existing mask untouched.
# Prints `changed` or `unchanged`.
set -eu
unit=/etc/systemd/system/squid.service
if [ -L "$unit" ] && [ "$(readlink "$unit")" = /dev/null ]; then
	echo unchanged
	exit 0
fi
mkdir -p /etc/systemd/system
ln -sfn /dev/null "$unit"
if command -v systemctl >/dev/null 2>&1; then
	systemctl daemon-reload 2>/dev/null || true
fi
echo changed
