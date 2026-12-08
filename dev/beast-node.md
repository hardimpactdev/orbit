# Enrolling Beast as a Real `app-dev` Node on Orbit Omega

This runbook lists the exact steps the main orchestrator runs on Beast (`10.44.0.7`, LAN `192.168.6.20`) to enroll Beast onto the standing Orbit Omega Gateway as a real `app-dev` node running alongside the existing Orbit.

Everything Omega creates on Beast uses the `orbit-omega` prefix and the `omega-instances` Incus project and ZFS dataset (`fast/omega-instances`). It never modifies old Orbit's `/etc/orbit`, `orbit-instances` project/pool, `fast/orbit-instances`, `orbitinst0`, `caddy.service`, `orbit-mailpit.service`, or `orbit-instance-egress.service`.

## Target Gateway

- **Gateway**: standing Orbit Omega Gateway on Beast (`http://10.44.0.7:8452`, old Orbit Process `2973`, `/home/nckrtl/omega-standing`)
- **NATS**: `nats://10.44.0.7:4252` (old Orbit Process `2972`)
- **Subject prefix / domain suffix**: `ORBIT_SUBJECT_PREFIX=omega`, `ORBIT_DOMAIN_SUFFIX=omega`
- **Auth**: since `bbb515e` the API admits callers by WireGuard address. Beast is the serving host (`ORBIT_SERVING_NODE=beast`), so calls from Beast need no token. There is no token any more: `etc/gateway.token` was removed on 2026-12-08.

## State (2026-12-08 23:10 UTC)

- Gateway and agent `f902c71`. Roles `app-dev` and `database`, both in sync, zero drift.
- Agent Tool 4 pinned to `f902c71` (`https://github.com/hardimpactdev/orbit-omega/releases/download/orbit-agent-f902c71/orbit-agent-f902c71-linux-x86_64.tar.gz`).
- Caddy 2.11.7 on `:8480`/`:8444`, driven over `/run/orbit-omega-caddy/admin.sock` (`--resume`). The PKI is the Fleet Root CA with intermediate `Orbit Node CA beast`. The `nckrtl.omega` leaf served on `:8444` was issued at 18:07 UTC by Caddy's own `Orbit` authority, before the node held the PKI. Caddy keeps that cached leaf until it renews it (it expires 2026-12-09 06:07 UTC). Clients reach `*.omega` through running Orbit's Caddy on `:443`, which the Mac trusts.
- Egress proxy `orbit-omega-proxy.service` on `10.253.2.1:3128`. No Squid. The netlink firewall runs in coexistence mode (ufw is active), so it keeps no table while there is no operator rule. Allow rules answer `firewall_rule.allow_unavailable`, and deny rules go into `inet orbit_omega_firewall`.
- Database server `beast-pg`: PostgreSQL 18.7 in the container `orbit-omega-db-beast-pg` (bollard), on `10.44.0.7:5432` and `10.253.2.1:5432`. Databases `nckrtl` (owner Instance 11, test pool `nckrtl_test*`), `nckrtl-prod` (attached to the production Instance on Shark), `conn-radar` (attached to 16) and `treadmill` (owner Instance 17, test pool `treadmill_test*`).
- Instances: `nckrtl.omega` (11, `default`), `nckrtl-feature.omega` (14, copy), `conn-radar.omega` (16, `default`), `feature.conn-radar.omega` (19, copy), `treadmill-website.omega` (17, `default`) and `feature.treadmill-website.omega` (20, copy). 16 and 17 moved here from Sabre, so the Mac reaches them through `:443`. Routes, Processes and databases: "Projects" in `dev/standing-gateway.md`.
- NATS WebSocket listener `ws://10.44.0.7:8453` for record events (`ORBIT_REALTIME_URL`).

## Sudo Needs on Beast

`POST /api/v1/nodes` connects to `nckrtl@10.44.0.7` over SSH using the Gateway's key (`gateway`) and runs its bootstrap script under `sudo -n` (passwordless sudo). Once running, `orbit-omega-agent.service` runs as `root`.

Before starting, confirm on Beast as `nckrtl`:

1. Passwordless sudo works: `sudo -n true`
2. Beast's `~/.ssh/id_ed25519.pub` is present in `~nckrtl/.ssh/authorized_keys` on Beast.

Root-level resources created by `node:add` + `role.add app-dev` on Beast (all isolated from old Orbit):

| Resource | Path / Name | Old Orbit Equivalent (untouched) |
| --- | --- | --- |
| Agent & config | `/etc/orbit-omega/`, `/opt/orbit-omega-agent/`, `/opt/orbit-omega-runtime/`, `/var/lib/orbit-omega/` | `/etc/orbit/`, `/opt/orbit-agent/`, `/opt/orbit-runtime/`, `/var/lib/orbit/` |
| Systemd units | `orbit-omega-agent.service`, `orbit-omega-caddy.service`, `orbit-omega-mailpit.service`, `orbit-omega-proxy.service` | `orbit-agent.service`, `caddy.service`, `orbit-mailpit.service`, `orbit-instance-egress.service` |
| System users | `orbit-omega-caddy`, `orbit-omega-mailpit`, `orbit-omega-proxy` | `caddy`, `orbit-mailpit`, `proxy` |
| Incus project & ZFS pool | Project `omega-instances`, pool `omega-instances` on new dataset `fast/omega-instances` (`user.orbit-omega.instance-host=true`) | Project `orbit-instances`, pool `orbit-instances` on `fast/orbit-instances` |
| Bridge & guard ACL | Bridge `orbitomegainst0` (auto-picked free `/24` in `10.253.0.0/16`, e.g. `10.253.2.1/24`, `raw.dnsmasq=port=0`), ACL `orbit-omega-instances`, UFW comments `orbitomegainst0-*` | Bridge `orbitinst0` (`10.253.0.1/24`), ACL `orbit-instances` |
| Egress proxy | Standalone `orbit-omega-proxy.service` (`/opt/orbit-omega-agent/current/bin/orbit-agent proxy --listen <gateway>:3128 --cidr <cidr>`), socket-boundary private TLD / non-global IPv4 / IPv6 rejection, static `NO_PROXY=localhost,127.0.0.1,::1,<gateway>,.orbit,.omega,.test,.prod` | `/etc/squid/orbit-instance-egress.conf`, table `inet orbit_instance_egress` |
| Caddy ports | `caddy_http_port: 8480`, `caddy_https_port: 8444` (loopback-trusted behind old Orbit Caddy) | `:80`, `:443` (and Reverb `:8443`) |
| Mailpit ports | `mailpit_smtp_port: 1125`, `mailpit_ui_port: 8125` | `0.0.0.0:1025`, `127.0.0.1:8025` |
| ZFS ARC cap | `/etc/modprobe.d/orbit-omega-instances-zfs.conf` (default keeps Beast's running `16466888192` bytes) | Existing host ARC cap (`16466888192`) |

## Step 1: Prepare the Standing Omega Gateway on Beast

Run on Beast as `nckrtl` (only the `/opt/orbit-omega-agent` stage uses `sudo`):

1. **Set `ORBIT_NAME_PREFIX` and `ORBIT_SSH_KEY_DIR` in `~/omega-standing/etc/gateway.env`** so `node:add` never defaults to the bare `orbit` prefix or reads `/etc/orbit/ssh`:

   ```sh
   install -d -m 0700 "$HOME/omega-standing/etc/ssh"
   install -m 0600 "$HOME/.ssh/id_ed25519" "$HOME/omega-standing/etc/ssh/gateway"
   grep -q '^ORBIT_NAME_PREFIX=' "$HOME/omega-standing/etc/gateway.env" \
     || printf 'ORBIT_NAME_PREFIX=orbit-omega\n' >> "$HOME/omega-standing/etc/gateway.env"
   grep -q '^ORBIT_SSH_KEY_DIR=' "$HOME/omega-standing/etc/gateway.env" \
     || printf 'ORBIT_SSH_KEY_DIR=%s/omega-standing/etc/ssh\n' "$HOME" >> "$HOME/omega-standing/etc/gateway.env"
   ```

2. **Stage and update the standing Gateway** to `main` (the standing database already holds Sabre and Shark's `8480`/`8443` Caddy ports in `nodes.settings`, and the `settings` API sets them):

   ```sh
   V=$(~/omega-standing/bin/stage)
   ~/omega-standing/bin/update "$V"
   ```

3. **Stage `/opt/orbit-omega-agent/current/bin/orbit-agent`** (the Gateway reads `/opt/<ORBIT_NAME_PREFIX>-agent/current/bin/orbit-agent` during `node:add`):

   ```sh
   sudo install -d -m 0755 "/opt/orbit-omega-agent/$V/bin"
   sudo install -m 0755 "$HOME/omega-standing/runtime/$V/bin/orbit-agent" "/opt/orbit-omega-agent/$V/bin/orbit-agent"
   sudo ln -sfn "$V" /opt/orbit-omega-agent/current.new
   sudo mv -T /opt/orbit-omega-agent/current.new /opt/orbit-omega-agent/current
   ```

## Step 2: Enroll Beast via `node:add`

Verify Beast's ED25519 SSH host key fingerprint:

```sh
FP=$(ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub | awk '{print $2}')
# Expected on Beast: SHA256:P+Saz952F2J21cRmRRe5LuGxNk+7zrdClGnJYBTSKNw
```

Send `POST /api/v1/nodes` to the standing Omega Gateway (`http://10.44.0.7:8452`):

```sh
curl -fsS -X POST http://10.44.0.7:8452/api/v1/nodes \
  -H "Content-Type: application/json" \
  -d "{
    \"name\": \"beast\",
    \"host\": \"10.44.0.7\",
    \"ssh_host_fingerprint\": \"$FP\",
    \"ssh_user\": \"nckrtl\",
    \"login_user\": \"nckrtl\",
    \"harden_ssh\": false,
    \"http_port\": 8480,
    \"https_port\": 8444,
    \"roles\": [\"app-dev\"],
    \"settings\": {
      \"caddy_http_port\": 8480,
      \"caddy_https_port\": 8444,
      \"instance_project\": \"omega-instances\",
      \"instance_pool\": \"omega-instances\",
      \"zfs_parent_dataset\": \"fast\",
      \"mailpit_smtp_port\": 1125,
      \"mailpit_ui_port\": 8125
    }
  }"
```

Why each setting is chosen:

- `harden_ssh: false`, `ssh_user: "nckrtl"`, `login_user: "nckrtl"`: keeps Beast's existing SSH daemon and `nckrtl` login untouched.
- `caddy_http_port: 8480`, `caddy_https_port: 8444`: avoids old Orbit's Caddy (`:80`, `:443`) and Reverb (`:8443`). Because `caddy_http_port != 80`, Omega's Caddy trusts `127.0.0.1/32` and `::1/128` (`trusted_proxies`) and serves private sites on loopback HTTP without redirecting back to HTTPS.
- `instance_project: "omega-instances"`, `instance_pool: "omega-instances"`, `zfs_parent_dataset: "fast"`: creates new ZFS dataset `fast/omega-instances` and Incus pool `omega-instances` tagged `user.orbit-omega.instance-host=true`, completely separate from `fast/orbit-instances` and project `orbit-instances`.
- `mailpit_smtp_port: 1125`, `mailpit_ui_port: 8125`: avoids old Orbit's Mailpit (`0.0.0.0:1025`, `127.0.0.1:8025`).
- `zfs_arc_max` omitted: Orbit's default `min(max(1 GiB, MemTotal / 8), running_zfs_arc_max)` preserves Beast's current `16466888192` (~15.3 GiB) cap and writes `/etc/modprobe.d/orbit-omega-instances-zfs.conf`.

Poll the returned Operation ID until `"status": "succeeded"`:

```sh
curl -fsS "http://10.44.0.7:8452/api/v1/operations/<operation_id>"
```

## Step 3: Forward `*.omega` from Old Orbit's Caddy to Omega's Caddy

Omega's Caddy listens on `127.0.0.1:8480` (HTTP) and `:8444` (HTTPS). Clients reach `*.omega` on `:80`/`:443` through Beast's existing Caddy, which forwards to `http://127.0.0.1:8480`.

### 3a. DNS for `*.omega`

Point `*.omega` at Beast's WireGuard address `10.44.0.7` (or LAN `192.168.6.20` on the LAN):

- On a workstation using Orbit's local resolver: `orbit dns:resolve omega 10.44.0.7`
- Or add a wildcard record `*.omega -> 10.44.0.7` in the VPN DNS resolver.

### 3b. Old Orbit Caddy Forwarding

Old Orbit's `RouteDomain::isValid` rejects leading wildcards (`*.omega`), so there are two ways to forward on Beast:

**Option A — Wildcard `*.omega` block in Beast's `/etc/caddy/Caddyfile` (forwards every Omega site at once):**

Add the following standalone block to `/etc/caddy/Caddyfile` outside any `# orbit:` site marker (old Orbit's `CaddyfileGroups` merge publisher preserves unmanaged site blocks; if old Orbit ever runs a full node Caddyfile rebuild, re-append this block):

```caddyfile
# Omega coexistence forwarder (not managed by old Orbit)
http://*.omega, https://*.omega {
	bind 10.44.0.7 192.168.6.20
	tls internal
	reverse_proxy 127.0.0.1:8480 {
		flush_interval -1
	}
}
```

Validate and reload old Orbit's Caddy:

```sh
sudo caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile
sudo systemctl reload caddy
```

**Option B — Per-hostname old Orbit custom proxy Route (survives full Caddyfile rebuilds and uses old Orbit's trusted CA):**

For any specific Omega site `<app>.omega` that needs an old-Orbit-CA certificate with zero manual Caddyfile edits:

```sh
orbit route:create --publication private --node beast --upstream http://127.0.0.1:8480 <app>.omega
```

## Step 4: Verify Without Touching Old Orbit

Run these checks on Beast after `node:add` finishes:

```sh
# 1. Node is online and app-dev is active in Omega Gateway
curl -fsS http://10.44.0.7:8452/api/v1/nodes/beast

# 2. ZFS dataset, Incus pool/project/bridge/ACL are isolated and dnsmasq DNS is off
zfs list fast/omega-instances fast/orbit-instances
incus storage list
incus storage get omega-instances user.orbit-omega.instance-host   # true
incus project list
incus network list                                                 # orbitomegainst0 alongside orbitinst0
incus network get orbitomegainst0 raw.dnsmasq                      # port=0
incus profile get default environment.NO_PROXY --project omega-instances
incus network acl show orbit-omega-instances

# 3. Omega services active alongside old Orbit services
systemctl is-active \
  orbit-omega-agent.service \
  orbit-omega-caddy.service \
  orbit-omega-mailpit.service \
  orbit-omega-proxy.service
systemctl is-active caddy.service orbit-mailpit.service orbit-instance-egress.service

# 4. Egress proxy and service listeners
ss -tlnp | grep -E ':(3128|8480|8444|1125|8125)\b'

# 5. ZFS ARC cap preserved
cat /etc/modprobe.d/orbit-omega-instances-zfs.conf
cat /sys/module/zfs/parameters/zfs_arc_max

# 6. End-to-end test: create a dev Instance + Route <app>.omega on beast, then check:
curl -fsS -H "Host: <app>.omega" http://127.0.0.1:8480/
curl -fsk --resolve "<app>.omega:443:10.44.0.7" https://<app>.omega/
```

## Upgrading Beast's Agent and Converging

Sudo is not used on Beast. Roll a new agent out through the agent Tool: publish the build as a pre-release (`orbit-agent-<sha>`), then `POST /api/v1/tools/4/update` with its pin, then `node:converge`. See "Update" and "Rollout to 5022509" in `dev/standing-gateway.md`, including how to swap across a presence or permission change. Since `0f13c6d` the Tool path also updates Sabre and Shark without sudo. The manual steps below need root and are kept only for a host where sudo is allowed:

```sh
V=$(~/omega-standing/bin/stage)
sudo install -d -m 0755 "/opt/orbit-omega-agent/$V/bin"
sudo install -m 0755 "$HOME/omega-standing/runtime/$V/bin/orbit-agent" "/opt/orbit-omega-agent/$V/bin/orbit-agent"
sudo ln -sfn "$V" /opt/orbit-omega-agent/current.new
sudo mv -T /opt/orbit-omega-agent/current.new /opt/orbit-omega-agent/current
sudo systemctl restart orbit-omega-agent.service

curl -fsS -X POST http://10.44.0.7:8452/api/v1/nodes/beast/converge \
  -H "Content-Type: application/json" \
  -d '{}'
```

`node:converge` detects bridge `raw.dnsmasq`, default profile `NO_PROXY`, and `orbit-omega-proxy.service` unit/service drift automatically (and cleans up any legacy `orbit-omega-instance-egress*.service` units on upgraded nodes without touching old Orbit's `orbit-instance-egress.service`), repairs the bridge and proxy unit in place, updates the default profile's static `NO_PROXY`, and keeps Beast's owned `fast/omega-instances` ZFS pool intact.

## Rollback

To remove the `app-dev` role cleanly (after destroying any Omega Instances on `beast`):

```sh
curl -fsS -X DELETE http://10.44.0.7:8452/api/v1/nodes/beast/roles/app-dev \
  -H "Content-Type: application/json" \
  -d '{"force":true}'
```

This removes the `omega-instances` project, `omega-instances` ZFS pool (`fast/omega-instances`), `orbitomegainst0` bridge and all `orbitomegainst0-*` UFW rules (including per-server database rules whose slugs contain digits), `orbit-omega-instances` guard ACL, `orbit-omega-proxy.service` and user `orbit-omega-proxy`, `orbit-omega-caddy`, `orbit-omega-mailpit`, and `/etc/modprobe.d/orbit-omega-instances-zfs.conf`, leaving old Orbit untouched.
