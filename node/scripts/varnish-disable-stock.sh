# Stops and disables Ubuntu's stock varnish.service after apt installs varnish so it does not
# listen on 0.0.0.0:6081 alongside Orbit's managed <prefix>-varnish.service.
# Prints `changed` or `unchanged`.
set -eu
changed=0
if systemctl is-enabled --quiet varnish.service 2>/dev/null; then
    systemctl disable varnish.service >/dev/null 2>&1 || true
    changed=1
fi
if systemctl is-active --quiet varnish.service 2>/dev/null; then
    systemctl stop varnish.service >/dev/null 2>&1 || true
    changed=1
fi
if [ "$changed" = "1" ]; then
    echo changed
else
    echo unchanged
fi
