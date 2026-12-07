# Reloads a running Caddy unit after a site file went; a stopped unit stays stopped.
# Args: unit. Prints `changed` or `unchanged`.
set -eu
if systemctl is-active --quiet "$1"; then
	systemctl reload "$1"
	echo changed
else
	echo unchanged
fi
