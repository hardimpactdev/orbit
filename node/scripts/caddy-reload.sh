# Reloads a running Caddy unit after a site file or a drop-in of the unit went; a stopped unit stays stopped.
# Args: unit. Prints `changed` or `unchanged`.
set -eu
systemctl daemon-reload
if systemctl is-active --quiet "$1"; then
	systemctl reload "$1"
	echo changed
else
	echo unchanged
fi
