# Sourced inside the disposable network, PID and mount namespaces.
chmod o+x /etc/orbit
mkdir -p /etc/orbit/swamp-role-worker
mount -t tmpfs -o mode=0755 node-add-ssh /etc/orbit/swamp-role-worker
install -o orbit -g orbit -m 0600 "$base/id" /etc/orbit/swamp-role-worker/ssh-identity
runuser -u orbit -- ssh-keygen -q -t ed25519 -N '' -f "$base/gateway-id"
cat "$base/id.pub" "$base/gateway-id.pub" >"$base/enrollment-authorized-keys"
chown orbit:orbit "$base/enrollment-authorized-keys"
chmod 0600 "$base/enrollment-authorized-keys"
authorized_keys=$base/enrollment-authorized-keys
printf 'utun0: flags=8051\n    inet 127.0.0.3 netmask 0xffffffff\n' >"$base/tunnel"
chmod 0444 "$base/tunnel"
install -o orbit -g orbit -m 0600 /dev/null "$base/reads"
cat >"$base/mac-read" <<'SCRIPT'
#!/bin/bash
set -eu
cd -- "$(dirname -- "$0")"
case "$SSH_ORIGINAL_COMMAND:${SSH_CONNECTION##* }" in
    "cat '/etc/ssh/ssh_host_ed25519_key.pub':22517") echo bootstrap-host-key >>reads; cat host.pub ;;
    "uname -sm:22517"|"'uname' '-sm':22517") echo bootstrap-uname >>reads; printf 'Darwin arm64\n' ;;
    "uname -sm:22"|"'uname' '-sm':22") echo managed-uname >>reads; printf 'Darwin arm64\n' ;;
    "ifconfig:22"|"'ifconfig':22") echo managed-ifconfig >>reads; cat tunnel ;;
    *) echo unexpected-command >>reads; exit 1 ;;
esac
SCRIPT
chmod 0555 "$base/mac-read"
