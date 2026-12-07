#!/usr/bin/env bash
# Before the relocation proof (root, in the clone, after fixture.sh).
# The clone has no ACME server, so s6n-edge2 stands in for Let's Encrypt issuing once DNS names it: the certificates
# wait in Orbit's own Caddy storage. The adopted sites trust the Orbit root at Orbit's path, as the real sites do.
# The Gateway's public DNS watch asks the proof's DNS stub and waits at most 15 minutes.
set -euo pipefail
cd /root/s6n-fixture
incus exec s6n-edge2 -- sh -c 'id orbit-caddy >/dev/null 2>&1 || useradd --system --home-dir /var/lib/orbit/caddy --shell /usr/sbin/nologin --user-group orbit-caddy; mkdir -p /var/lib/orbit/caddy'
S=/var/lib/orbit/caddy/certificates/acme-v02.api.letsencrypt.org-directory
for d in shop.example.com www.example.com sync.example.app; do
  for ext in crt key json; do incus file push -p --mode 0600 "$d.$ext" "s6n-edge2$S/$d/$d.$ext"; done
done
incus exec s6n-edge2 -- chown -R orbit-caddy:orbit-caddy /var/lib/orbit/caddy
incus file push -p orbit.pem s6n-edge2/usr/local/share/ca-certificates/orbit-managed-root-ca.crt
incus exec gateway -- sh -c 'grep -q ^ORBIT_PUBLIC_DNS= /etc/orbit/gateway.env || printf "ORBIT_PUBLIC_DNS=10.232.2.22:53\nORBIT_INGRESS_DNS_WATCH_SECS=900\n" >> /etc/orbit/gateway.env'
incus exec s6n-edge2 -- find /var/lib/orbit/caddy -type f
incus exec gateway -- grep -c ORBIT_PUBLIC_DNS /etc/orbit/gateway.env
