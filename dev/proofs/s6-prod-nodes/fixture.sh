#!/usr/bin/env bash
# The prod-like state the adoption proof starts from (root, in the fan-out clone, after inner-nodes.sh).
#
# s6n-edge: the node's own Caddy as Orbit's Node Caddy build writes it on the real ingress node: the global block
# (`auto_https disable_certs`, `order abort first`, metrics), then one `# orbit: ingress route-<id>` site per public Route
# with `tls force_automate`, forwarding to the old Router over HTTPS with the Orbit root, or to a Process over HTTP.
# Their "Let's Encrypt" certificates sit in Caddy's storage where ACME puts them, signed by a stand-in CA, so a reissue
# shows as a new fingerprint and new files.
# s6n-services: private .orbit sites on Orbit-signed certificates (/etc/caddy/orbit-certificates/<scope>/current).
# s6n-router: the old Router (:443) and Omega's app-prod Caddy on its own port (:8444) answer "<who> <host>", a Process
# listener on :8095, and a public DNS stub (dnsmasq, TTL 30) that names s6n-edge for the public names.
set -euo pipefail
W=/root/s6n-fixture
rm -rf $W && mkdir -p $W && cd $W
PUBLIC="shop.example.com www.example.com sync.example.app"
PRIVATE="recall.orbit vault.orbit executor.orbit swamp.orbit"

ca() { openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=$2" -keyout "$1.key" -out "$1.pem" 2>/dev/null; }
leaf() { # ca name days -> name.key name.crt
  openssl req -newkey rsa:2048 -nodes -subj "/CN=$2" -keyout "$2.key" -out "$2.csr" 2>/dev/null
  printf 'subjectAltName=DNS:%s\n' "$2" > "$2.ext"
  openssl x509 -req -in "$2.csr" -CA "$1.pem" -CAkey "$1.key" -days "$3" -extfile "$2.ext" -out "$2.crt" 2>/dev/null
}
ca le "Proof stand-in for Let's Encrypt R11"
ca orbit "Orbit proof root CA"
for d in $PUBLIC; do leaf le "$d" 80; done
for d in $PRIVATE shop.example.com www.example.com; do mkdir -p orbit-$d && (cd orbit-$d && leaf ../orbit "$d" 300); done

push() { incus file push -p --uid "${4:-0}" --gid "${5:-0}" --mode "${3:-0644}" "$1" "$2"; }

# ---- s6n-router: old Router :443, Omega app-prod :8444, Process :8095, public DNS stub ----
# Caddy reads one pair per site; write the sites out per name.
{
  printf '{\n\tauto_https off\n}\n'
  for d in shop.example.com www.example.com; do
    printf 'https://%s:443 {\n\ttls /etc/caddy/certs/%s.crt /etc/caddy/certs/%s.key\n\trespond "old-router {host}" 200\n}\n' "$d" "$d" "$d"
    printf 'https://%s:8444 {\n\ttls /etc/caddy/certs/%s.crt /etc/caddy/certs/%s.key\n\trespond "omega-prod {host}" 200\n}\n' "$d" "$d" "$d"
  done
  printf 'http://:8095 {\n\trespond "sync-process {host}" 200\n}\n'
} > router.Caddyfile
incus exec s6n-router -- mkdir -p /etc/caddy/certs
for d in shop.example.com www.example.com; do
  push orbit-$d/$d.crt s6n-router/etc/caddy/certs/$d.crt 0644
  push orbit-$d/$d.key s6n-router/etc/caddy/certs/$d.key 0644
done
push router.Caddyfile s6n-router/etc/caddy/Caddyfile
incus exec s6n-router -- systemctl restart caddy
cat > s6n-dns.service <<'U'
[Unit]
Description=Public DNS stub for the slice 6 proof
After=network-online.target
[Service]
ExecStart=/usr/sbin/dnsmasq --keep-in-foreground --no-resolv --no-hosts --bind-interfaces --listen-address=10.232.2.22 --local-ttl=30 --conf-file=/etc/s6n-dns.conf
Restart=always
[Install]
WantedBy=multi-user.target
U
: > s6n-dns.conf
for d in $PUBLIC; do echo "address=/$d/10.232.2.21" >> s6n-dns.conf; done
push s6n-dns.service s6n-router/etc/systemd/system/s6n-dns.service
push s6n-dns.conf s6n-router/etc/s6n-dns.conf
incus exec s6n-router -- sh -c 'systemctl daemon-reload && systemctl enable --now s6n-dns && systemctl restart s6n-dns'

# ---- s6n-edge: the ingress node's own Caddy ----
ROOT=/usr/local/share/ca-certificates/orbit-managed-root-ca.crt
cat > edge.Caddyfile <<C
# Managed by Orbit: Node Caddy build
{
    auto_https disable_certs
    order abort first
    metrics {
        per_host
    }
}

# orbit: ingress route-389
shop.example.com {
    bind 0.0.0.0
    tls force_automate
    reverse_proxy https://10.232.2.22 {
    header_up Host shop.example.com
    transport http {
        tls_server_name shop.example.com
        tls_trusted_ca_certs $ROOT
    }
}
}

# orbit: ingress route-263
www.example.com {
    bind 0.0.0.0
    tls force_automate
    reverse_proxy https://10.232.2.22 {
    header_up Host www.example.com
    transport http {
        tls_server_name www.example.com
        tls_trusted_ca_certs $ROOT
    }
}
}

# orbit: ingress route-277
sync.example.app {
    bind 0.0.0.0
    tls force_automate
    reverse_proxy http://10.232.2.22:8095 {
        header_up Host sync.example.app
    }
}
C
push orbit.pem s6n-edge$ROOT 0644
incus exec s6n-edge -- update-ca-certificates >/dev/null 2>&1 || true
S=/var/lib/caddy/.local/share/caddy/certificates/acme-v02.api.letsencrypt.org-directory
CADDY_UID=$(incus exec s6n-edge -- id -u caddy); CADDY_GID=$(incus exec s6n-edge -- id -g caddy)
for d in $PUBLIC; do
  printf '{"sans":["%s"],"issuer_data":{"url":"https://acme-v02.api.letsencrypt.org/acme/cert/proof","ca":"https://acme-v02.api.letsencrypt.org/directory"}}' "$d" > "$d.json"
  for ext in crt key json; do push "$d.$ext" "s6n-edge$S/$d/$d.$ext" 0600 "$CADDY_UID" "$CADDY_GID"; done
done
incus exec s6n-edge -- chown -R caddy:caddy /var/lib/caddy/.local
push edge.Caddyfile s6n-edge/etc/caddy/Caddyfile 0644
incus exec s6n-edge -- systemctl restart caddy

# ---- s6n-services: private .orbit sites on Orbit certificates, one local listener each ----
: > services.Caddyfile
printf '# Managed by Orbit: Node Caddy build\n{\n    auto_https disable_certs\n    order abort first\n}\n' >> services.Caddyfile
port=4400
id=160
for d in $PRIVATE; do
  port=$((port + 1)); id=$((id + 1))
  dir=/etc/caddy/orbit-certificates/route-$id/current
  incus exec s6n-services -- mkdir -p "$dir"
  push orbit-$d/$d.crt "s6n-services$dir/cert.pem" 0640 0 "$(incus exec s6n-services -- id -g caddy)"
  push orbit-$d/$d.key "s6n-services$dir/key.pem" 0640 0 "$(incus exec s6n-services -- id -g caddy)"
  printf '\n# orbit: app-prod route-%s\nhttps://%s {\n    bind 0.0.0.0\n    tls %s/cert.pem %s/key.pem\n    reverse_proxy http://127.0.0.1:%s\n}\n' \
    "$id" "$d" "$dir" "$dir" "$port" >> services.Caddyfile
  cat > "s6n-backend-$port.service" <<U
[Unit]
Description=Proof backend for $d
[Service]
ExecStart=/usr/bin/caddy respond --listen 127.0.0.1:$port --body "$d backend"
Restart=always
[Install]
WantedBy=multi-user.target
U
  push "s6n-backend-$port.service" "s6n-services/etc/systemd/system/s6n-backend-$port.service"
  incus exec s6n-services -- sh -c "systemctl daemon-reload && systemctl enable --now s6n-backend-$port >/dev/null 2>&1"
done
push services.Caddyfile s6n-services/etc/caddy/Caddyfile 0644
incus exec s6n-services -- systemctl restart caddy

cp le.pem orbit.pem $W/ 2>/dev/null || true
echo "fixture ready in $W (le.pem: the stand-in LE CA, orbit.pem: the Orbit root)"
