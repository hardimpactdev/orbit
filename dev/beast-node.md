# Enrolling Beast as a Real `app-dev` Node on Orbit Omega

This runbook lists the exact steps the main orchestrator runs on Beast (`10.44.0.7`, LAN `192.168.6.20`) to enroll Beast onto the standing Orbit Omega Gateway as a real `app-dev` node running alongside the existing Orbit.

Everything Omega creates on Beast uses the `orbit-omega` prefix and the `omega-instances` Incus project and ZFS dataset (`fast/omega-instances`). It never modifies old Orbit's `/etc/orbit`, `orbit-instances` project/pool, `fast/orbit-instances`, `orbitinst0`, `caddy.service`, `orbit-mailpit.service`, or `orbit-instance-egress.service`.

## Target Gateway

- **Gateway**: standing Orbit Omega Gateway on Beast (`http://10.44.0.7:8452`, old Orbit Process `2973`, `/home/nckrtl/omega-standing`)
- **NATS**: `nats://10.44.0.7:4252` (old Orbit Process `2972`)
- **Subject prefix / domain suffix**: `ORBIT_SUBJECT_PREFIX=omega`, `ORBIT_DOMAIN_SUFFIX=omega`
- **Bearer token**: `~/omega-standing/etc/gateway.token` (never print it into logs or chat)

## Sudo Needs on Beast

`POST /api/v1/nodes` connects to `nckrtl@10.44.0.7` over SSH using the Gateway's key (`gateway`) and runs its bootstrap script under `sudo -n` (passwordless sudo). Once running, `orbit-omega-agent.service` runs as `root`.

Before starting, confirm on Beast as `nckrtl`:

1. Passwordless sudo works: `sudo -n true`
2. Beast's `~/.ssh/id_ed25519.pub` is present in `~nckrtl/.ssh/authorized_keys` on Beast.

Root-level resources created by `node:add` + `role.add app-dev` on Beast (all isolated from old Orbit):

| Resource | Path / Name | Old Orbit Equivalent (untouched) |
| --- | --- | --- |
| Agent & config | `/etc/orbit-omega/`, `/opt/orbit-omega-agent/`, `/opt/orbit-omega-runtime/`, `/var/lib/orbit-omega/` | `/etc/orbit/`, `/opt/orbit-agent/`, `/opt/orbit-runtime/`, `/var/lib/orbit/` |
| Systemd units | `orbit-omega-agent.service`, `orbit-omega-caddy.service`, `orbit-omega-mailpit.service`, `orbit-omega-instance-egress-table.service`, `orbit-omega-instance-egress.service` | `orbit-agent.service`, `caddy.service`, `orbit-mailpit.service`, `orbit-instance-egress.service` |
| System users | `orbit-omega-caddy`, `orbit-omega-mailpit`, `orbit-omega-egress` | `caddy`, `orbit-mailpit`, `proxy` |
| Incus project & ZFS pool | Project `omega-instances`, pool `omega-instances` on new dataset `fast/omega-instances` (`user.orbit-omega.instance-host=true`) | Project `orbit-instances`, pool `orbit-instances` on `fast/orbit-instances` |
| Bridge & guard ACL | Bridge `orbitomegainst0` (auto-picked free `/24` in `10.253.0.0/16`, e.g. `10.253.2.1/24`, `raw.dnsmasq=port=0`), ACL `orbit-omega-instances`, UFW comments `orbitomegainst0-*` | Bridge `orbitinst0` (`10.253.0.1/24`), ACL `orbit-instances` |
| Egress proxy | `/etc/squid/orbit-omega-instance-egress.conf`, `/etc/orbit-omega/instance-egress/egress.nft`, nftables table `inet orbit_omega_instance_egress` (verified with `nft list table`, `PartOf`/`ReloadPropagatedFrom=nftables.service`, stock `squid.service` stays masked to `/dev/null`), base `NO_PROXY=localhost,127.0.0.1,::1,<gateway>` plus per-Instance attached hosts and private names | `/etc/squid/orbit-instance-egress.conf`, table `inet orbit_instance_egress` |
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

2. **Stage and update the standing Gateway** to `main` (includes migrations `2026_12_07_980000_node_role_settings` and `2026_12_08_000000_backfill_node_role_settings`, which backfill Sabre and Shark's `8480`/`8443` Caddy ports from their stored `node.add` inputs before Beast is enrolled, plus the `settings` API):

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
TOKEN=$(cat ~/omega-standing/etc/gateway.token)
curl -fsS -X POST http://10.44.0.7:8452/api/v1/nodes \
  -H "Authorization: Bearer $TOKEN" \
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
curl -fsS -H "Authorization: Bearer $TOKEN" "http://10.44.0.7:8452/api/v1/operations/<operation_id>"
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
curl -fsS -H "Authorization: Bearer $TOKEN" http://10.44.0.7:8452/api/v1/nodes/beast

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
  orbit-omega-instance-egress-table.service \
  orbit-omega-instance-egress.service
systemctl is-active caddy.service orbit-mailpit.service orbit-instance-egress.service

# 4. Egress proxy nftables table and listeners
sudo nft list table inet orbit_omega_instance_egress
ss -tlnp | grep -E ':(3128|8480|8444|1125|8125)\b'

# 5. ZFS ARC cap preserved
cat /etc/modprobe.d/orbit-omega-instances-zfs.conf
cat /sys/module/zfs/parameters/zfs_arc_max

# 6. End-to-end test: create a dev Instance + Route <app>.omega on beast, then check:
curl -fsS -H "Host: <app>.omega" http://127.0.0.1:8480/
curl -fsk --resolve "<app>.omega:443:10.44.0.7" https://<app>.omega/
```

## Upgrading Beast's Agent and Converging

When `orbit-agent` changes on `main`, stage the new build into `/opt/orbit-omega-agent/`, restart `orbit-omega-agent.service`, and converge `beast` through the standing Gateway:

```sh
V=$(~/omega-standing/bin/stage)
sudo install -d -m 0755 "/opt/orbit-omega-agent/$V/bin"
sudo install -m 0755 "$HOME/omega-standing/runtime/$V/bin/orbit-agent" "/opt/orbit-omega-agent/$V/bin/orbit-agent"
sudo ln -sfn "$V" /opt/orbit-omega-agent/current.new
sudo mv -T /opt/orbit-omega-agent/current.new /opt/orbit-omega-agent/current
sudo systemctl restart orbit-omega-agent.service

TOKEN=$(cat ~/omega-standing/etc/gateway.token)
curl -fsS -X POST http://10.44.0.7:8452/api/v1/nodes/beast/converge \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{}'
```

`node:converge` detects bridge `raw.dnsmasq`, default profile `NO_PROXY`, and egress table/unit/config drift automatically (including `NeedDaemonReload` and stale Squid configs even when files on disk already match), repairs the bridge and egress table/units in place, updates the default profile and existing Instances' `NO_PROXY` (leaving a container untouched and failing the converge on any ACL or `/etc/hosts` read error), and keeps Beast's owned `fast/omega-instances` ZFS pool intact.

## Rollback

To remove the `app-dev` role cleanly (after destroying any Omega Instances on `beast`):

```sh
curl -fsS -X DELETE http://10.44.0.7:8452/api/v1/nodes/beast/roles/app-dev \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"force":true}'
```

This removes the `omega-instances` project, `omega-instances` ZFS pool (`fast/omega-instances`), `orbitomegainst0` bridge and all `orbitomegainst0-*` UFW rules (including per-server database rules whose slugs contain digits), `orbit-omega-instances` guard ACL, `orbit-omega-instance-egress*` units/nftables table/config/user, `orbit-omega-caddy`, `orbit-omega-mailpit`, and `/etc/modprobe.d/orbit-omega-instances-zfs.conf`, leaving old Orbit untouched.
