#!/usr/bin/env bash
# Puts /tmp/orbit-agent and /tmp/orbit-gateway (this branch's release build) into the clone (root, in the clone):
# the Gateway in the runtime folder, the agent in the Gateway's agent folder and on each proof node, then restarts them.
set -euo pipefail
V=$(readlink /srv/omega-runtime/current)
install -m 0755 -o 1000000 -g 1000000 /tmp/orbit-gateway "/srv/omega-runtime/$V/bin/.orbit-gateway.new"
mv -f "/srv/omega-runtime/$V/bin/.orbit-gateway.new" "/srv/omega-runtime/$V/bin/orbit-gateway"
install -m 0755 -o 1000000 -g 1000000 /tmp/orbit-agent "/srv/omega-runtime/$V/bin/.orbit-agent.new"
mv -f "/srv/omega-runtime/$V/bin/.orbit-agent.new" "/srv/omega-runtime/$V/bin/orbit-agent"
incus exec gateway -- sh -c "cp /opt/orbit-runtime/current/bin/orbit-agent /opt/orbit-agent/current/bin/.new && mv -f /opt/orbit-agent/current/bin/.new /opt/orbit-agent/current/bin/orbit-agent && systemctl restart orbit-gateway"
for n in s6n-edge s6n-services s6n-edge2; do
  incus info "$n" >/dev/null 2>&1 || continue
  incus file push --mode 0755 /tmp/orbit-agent "$n/opt/orbit-agent/current/bin/.new" 2>/dev/null || continue
  incus exec "$n" -- sh -c 'mv -f /opt/orbit-agent/current/bin/.new /opt/orbit-agent/current/bin/orbit-agent && systemctl restart orbit-agent'
done
sleep 4
incus exec gateway -- systemctl is-active orbit-gateway
for n in s6n-edge s6n-services s6n-edge2; do incus exec "$n" -- sha256sum /opt/orbit-agent/current/bin/orbit-agent 2>/dev/null || true; done
