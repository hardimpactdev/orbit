"""Install disposable Node credentials before the private executor starts."""
from pathlib import Path
import sys

base = Path(sys.argv[1])
target = base / "fixture/target.sh"
source = target.read_text()
anchor = 'enter /usr/local/bin/orbit-agent execute serve'
profile = r'''keydir="$M/etc/orbit/executor"
install -m 0600 "$(dirname "$0")/../releases/rust/apps/gateway/resources/agent/schedule-transient-profiles.json" "$keydir/transient-profiles.json"
(
    umask 077
    pem=$(mktemp "$keydir/transient-key.XXXXXXXX")
    trap 'rm -f -- "$pem"' EXIT
    openssl genpkey -algorithm X25519 -out "$pem"
    openssl pkey -in "$pem" -outform DER | tail -c 32 | base64 >"$keydir/transient.key"
    openssl pkey -in "$pem" -pubout -outform DER | tail -c 32 | base64 >"$T/transient.pub"
    chmod 0644 "$T/transient.pub"
)
'''
assert source.count(anchor) == 1
target.write_text(source.replace(anchor, profile + anchor))

holder = base / "fixture/holder.sh"
source = holder.read_text()
anchor = "ip link set lo up"
assert source.count(anchor) == 1
holder.write_text(source.replace(anchor, anchor + "\nmount --make-rprivate /\nmount -t tmpfs -o mode=1777 schedule-proof-tmp /tmp"))
