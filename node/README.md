# Node files

What the agent installs on a node. The agent embeds these files in its binary; `role.add` writes them with `{{name}}` placeholders filled, and runs the scripts with `sh -c`. Every name a role creates starts with `ORBIT_NAME_PREFIX` (`orbit` by default, `orbit-omega` on nodes shared with the running Orbit).

| File | Used by | Becomes |
| --- | --- | --- |
| `caddy/Caddyfile` | app-dev, app-prod, websocket | `/etc/<prefix>/caddy/Caddyfile`; sites go in `/etc/<prefix>/caddy/sites/*.caddy` |
| `caddy/websocket-registry.caddy` | websocket | `sites/websocket-registry.caddy`: Reverb's registry endpoint on `127.0.0.1:<ORBIT_WEBSOCKET_PORT + 1>` |
| `systemd/caddy.service` | app-dev, app-prod, websocket | `<prefix>-caddy.service` |
| `systemd/caddy-websocket.conf` | websocket | the drop-in `<unit>.d/<prefix>-websocket.conf` of the Caddy unit that serves the node's sites (`<prefix>-caddy.service` or an adopted Caddy's unit): the registry token, and a start after `incus.service` with restarts until the Instance bridge's address exists |
| `systemd/mailpit.service` | app-dev | `<prefix>-mailpit.service` |
| `systemd/websocket.service` | websocket | `<prefix>-websocket.service` |
| `scripts/fetch.sh` | all downloads | a pinned file in `/var/cache/<prefix>/`, checked by SHA-256 |
| `scripts/caddy-binary.sh` | Caddy | `/opt/<prefix>/caddy/<version>/caddy`, from Caddy's pinned `.deb` |
| `scripts/runtime-build.sh` | app-dev, app-prod, websocket | `/opt/<prefix>-runtime` and `/opt/<prefix>-production-runtime` |
| `scripts/registry-cert.sh` | websocket | the registry endpoint's self-signed certificate in `/etc/<prefix>/websocket-registry/`; the key's group follows the serving Caddy |
| `scripts/incus-install.sh` | app-dev, app-prod | Incus 7.0.2 (`incus-base`, `incus-client`) from Orbit's pinned packages, once |
| `scripts/instance-image.sh`, `instances/image-prepare.sh` | app-dev, app-prod | the Instance image `<prefix>-instance` in the project; the build container reads the package index through `ORBIT_INSTANCE_PROXY` |
| `scripts/instance-host-check.sh` | app-dev, app-prod removal | refuses (`instance.host_busy`) before any part goes: a container in the project, or a user outside it of the role's pool |
| `scripts/instance-host-remove.sh` | app-dev, app-prod | removes the project, then the bridge once unused |
| `instances/frankenphp.Caddyfile` | `instance.start` | `/etc/<prefix>/frankenphp.Caddyfile` in each Instance container |

## What each role installs

- **app-dev:** Caddy, the development runtime folder `/opt/<prefix>-runtime/current/` with `php/8.5/bin/{php,frankenphp}` (static PHP 8.5.13, FrankenPHP 1.13.5), Composer 2.9.5, Node.js 24.22.1 (`bin/{node,npm,npx}`), and Vite+ 1.4.0 (`bin/vp` linked to `vite-plus-home`), the Instance container host (below) with the Incus project `<prefix>-instances`, and Mailpit 1.34.1 as the release Tool `mailpit` (`/opt/<prefix>/tools/bin/mailpit`), run as `<prefix>-mailpit.service` by the user `<prefix>-mailpit` with its database in `/var/lib/<prefix>/mailpit`. `/etc/<prefix>/mailpit.env` puts SMTP on the bridge's own address and the web UI on `127.0.0.1`; with ufw active, the rule `<bridge>-mail` admits SMTP from the bridge.
- **app-prod:** Caddy, the production runtime folder `/opt/<prefix>-production-runtime/`, and the container host with the Incus project `<prefix>-releases`, which admits unprivileged containers (release containers share one ID map).
- **database:** `docker.io`, as Orbit's role does. When ufw is active and the node has an Instance bridge, the rule `<bridge>-database` admits TCP traffic on `<ORBIT_POSTGRES_PORT>` from the bridge to the bridge's address (removed with the role). `database:server:create` (`database_server.create`) runs PostgreSQL 18 in Docker (`postgres:18` at a pinned digest) on `<ORBIT_POSTGRES_PORT>`, published on the node's private address (its `host` in the Gateway) and, when the node has it, the Instance bridge's address; never on `127.0.0.1`. Restart `unless-stopped`, data in the volume `<prefix>-postgres-data`. As in Orbit, the Gateway generates the admin password and keeps it encrypted. The node gets it for the first start only: a 0600 file in `/run/<prefix>/postgres/` (tmpfs) that the agent removes as soon as the container is created. After an admin login over TCP the agent makes the container again without the password, logs in again, and `docker inspect` no longer shows it.
- **websocket:** Caddy, the development runtime folder, and Reverb (`hardimpactdev/orbit-reverb` at Orbit's pinned ref) on `127.0.0.1:<ORBIT_WEBSOCKET_PORT>`, run as the agent user `<prefix>` with `orbit:reverb:start`. When ufw is active and the node has an Instance bridge, the rule `<bridge>-websocket` admits TCP traffic on `8443` (Reverb's private listener for Instances) from the bridge to the bridge's address (removed with the role). The agent builds each release in `/opt/<prefix>/websocket.releases/release.<random>` under the lock `/opt/<prefix>/websocket.install.lock`: clone, fetch of the ref, Composer install and an `orbit:reverb:start --help` check. Only a release that passed is linked at `/opt/<prefix>/websocket`; the link is in the restart paths of `<prefix>-websocket.service`, so Reverb restarts on it. The current and the previous release stay. Reverb loads its apps from a registry endpoint over HTTPS and applies changes without a restart, as in Orbit. Orbit's Reverb pulls the Gateway; here the node's Caddy serves the snapshot the agent writes to `/var/lib/<prefix>/websocket-registry/snapshot.json` (`websocket.registry_apply`). The registry token (`/etc/<prefix>/websocket/registry.env`) and the revision-hint token (`notification.env`) are 0600 files systemd passes to Caddy and Reverb; Caddy gets the registry token through a drop-in of whichever Caddy unit serves the node's sites, adopted or not. The first snapshot is empty; the first one from the Gateway carries its epoch, so Reverb restarts once.
- **gateway:** nothing; the Gateway node's bootstrap installs the Gateway.

### The Instance container host

As Orbit's app-dev convergence prepares a Node:

- **Incus** from Orbit's pinned 7.0.2 packages. A node that already runs Incus keeps it. On a node inside a container (`systemd-detect-virt --container`), Incus runs without AppArmor, which cannot load a profile there: the drop-in `/etc/systemd/system/incus.service.d/<prefix>-nested.conf` sets `INCUS_SECURITY_APPARMOR=false` before Incus first starts, and a running Incus restarts to take it.
- **Git** from the distribution: the node keeps each Instance's mirror. **zstd** too: Incus packs and unpacks an Instance transfer's export with it.
- **Pool** `<prefix>-instances` (`<prefix>-releases` for app-prod), ZFS or btrfs, so a copy is a clone. On a real node with `zfs_parent_dataset` set, the role verifies the parent exists and fails closed (`instance.host_unavailable`) if `<zfs_parent_dataset>/<pool>` already exists without being this prefix's own Incus pool (`user.<prefix>.instance-host=true`), then creates a ZFS pool on `<zfs_parent_dataset>/<pool>` carrying that owner tag. Without `zfs_parent_dataset`, a real node needs its ZFS pool before the role is added. A node inside a container gets a btrfs pool in `/var/lib/<prefix>/instance-pool` (`release-pool`): the role makes that folder (mode 0711) and the pool, which carries `user.<prefix>.instance-host=true`. The folder must lie on btrfs, a btrfs root or mount; otherwise `role.add` fails with `instance.host_unavailable` and the role is not recorded.
- **Bridge** with NAT on the first free `/24` of `10.253.0.0/16`, `ipv6.address=none`, and `raw.dnsmasq=port=0` so dnsmasq serves DHCP without exposing DNS on port 53 to containers. When ufw is active on the node, containers get DHCP, bridge forwarding, and egress proxy access through ufw rules commented `<bridge>-dhcp`, `-forward`, and `-egress` (plus `-mail`, `-websocket`, and `-database` for those roles). Removing the bridge removes these rules.
- **Project** with Orbit's restrictions: only that bridge, only isolated unprivileged containers (unprivileged containers on the shared map for `<prefix>-releases`), no VMs. Backups are allowed, because an Instance transfer moves the container as its `incus export`.
- **Default profile**: the root disk on the pool, `eth0` on the bridge behind the guard ACL (below) with port isolation and IPv4/MAC filtering, and the runtime folder mounted read-only at its own path (idmapped, or unshifted on a nested node). Every session gets the runtime folder's `PATH`, `VP_HOME=/var/lib/<prefix>/vite-plus-home`, `VP_NO_UPDATE_CHECK=1`, `HTTP_PROXY`/`HTTPS_PROXY` (`http://<gateway>:3128`), `NO_PROXY`/`no_proxy` (`localhost,127.0.0.1,::1,<gateway>`), and `NODE_USE_ENV_PROXY=1`. Converging the host also updates `NO_PROXY`/`no_proxy` on existing containers in the project from their attached ACL endpoints and managed `/etc/hosts` names.
- **Egress proxy**: dedicated Squid (`<prefix>-instance-egress.service`, `/etc/squid/<prefix>-instance-egress.conf`, user `<prefix>-egress`, `-n <service_name>`) on `<gateway>:3128` bound to nftables table `inet <prefix>_instance_egress` (`/etc/<prefix>/instance-egress/egress.nft`, `<prefix>-instance-egress-table.service`). The table unit binds to `nftables.service` (`PartOf` and `ReloadPropagatedFrom`) and Squid binds to the table unit (`BindsTo`, `PartOf`, `ExecStartPre=nft list table`). Both converge and the drift check verify the live table with `nft list table`, Squid's service state and config, the bridge's `raw.dnsmasq=port=0`, and the default profile's `NO_PROXY`.
- **Image** `<prefix>-instance`, from `images:ubuntu/26.04` with Orbit's packages, the users `www-data` (FrankenPHP and Processes) and `agent` (2750, owner of `/srv/workspace`, passwordless sudo), the writable Vite+ home `/var/lib/<prefix>/vite-plus-home` linked to the runtime folder's `current/vite-plus-home`, and the apt proxy file `/etc/apt/apt.conf.d/90<prefix>-egress` so `sudo apt-get` works without proxy flags. As in Orbit's `instance-image.yml`, the build container has no DNS of its own: it gets the proxy from the project's default profile like every container, and `apt-get update` runs until the archive answers through the proxy (30 tries, 2 s apart).

- **Guard ACL** `<prefix>-instances` in Incus's default project, on every container NIC with default `reject` both ways: egress only to the bridge gateway's egress proxy (port 3128) and Mailpit SMTP on `app-dev`, and ingress only from the bridge's address (the node's Caddy). Attached database or websocket servers open only their exact endpoints in each Instance's own ACL.

Each Instance is the container `instance-<id>`. When it attaches a server, it gets its own ACL `<prefix>-instance-<id>` with one `allow` rule per attached server, on its `eth0` beside the guard; it goes with its last attachment and with the container. A Project's default comes from the image and its `seed-<commit>` snapshot is the seed. Every other Instance copies the seed. The node keeps a bare mirror of each Instance's repository in `/var/lib/<prefix>/instance-repositories/<id>.git` and brings the branch into the container as a bundle.

`role.remove` stops and removes what the role installed. Caddy and the runtime folders stay while another installed role uses them. The agent runs from its own folder, `/opt/<prefix>-agent` (README.md, "The agent folder"), which no role writes or removes; the agent records installed roles in `/var/lib/<prefix>/agent/roles/`. A pool that carries the role's `user.<prefix>.instance-host` key goes with the role's project, and so does its folder (a folder the node mounts stays, emptied); removal refuses with `instance.host_busy` while the project holds a container or something outside the project uses that pool. That check (`instance-host-check.sh`) runs before any part of the role goes, so a refused removal leaves Mailpit and its mail in place. A pool without the key stays. The PostgreSQL volume and password stay unless the action has `"purge": true`. Apt packages and the agent user stay.

## Libraries the agent calls

The agent's whole actions call the executor crates ported from the old Orbit agent:

| Crate | Used for |
| --- | --- |
| `crates/incus` | Containers, snapshots, devices, commands in a container, the pool, bridge, project and default profile, through the Incus REST API on its socket |
| `crates/host` | Files, folders, links and units on the node and files inside containers (`incus file`), guarded Caddy publication under `/run/lock/<prefix>/caddy.lock`, and the role lock `/var/lib/<prefix>/agent/roles.lock` |
| `crates/git` | The node's mirror of an Instance's repository, its bundle, and the fetch and checkout in the workspace as `agent` |
| `crates/docker` | The PostgreSQL container, image and volume, through the Docker Engine API |

Packages, users, the Instance image build, the container host's removal, the downloads and the runtime builds stay scripts.

## Agent settings

| Variable | Default |
| --- | --- |
| `ORBIT_NAME_PREFIX` | `orbit` |
| `ORBIT_HTTP_PORT`, `ORBIT_HTTPS_PORT` | `80`, `443` |
| `ORBIT_WEBSOCKET_PORT` | `8790` |
| `ORBIT_POSTGRES_PORT` | `5432` |
| `ORBIT_MAILPIT_SMTP_PORT`, `ORBIT_MAILPIT_UI_PORT` | `1025`, `8025`: Mailpit's SMTP on the Instance bridge's address and its web UI on the node's loopback |
| `ORBIT_INSTANCE_PROXY` | none: the HTTP proxy Instance containers and the image build container reach the internet through, such as `http://10.253.0.1:3128`. node:add writes it from its `instance_proxy` input. |
| `HTTPS_PROXY` | none: the node's egress proxy, a plain `http://<host>:<port>` relay. Every download of the agent goes through it: Git fetches and release Tool and APT signing key downloads (Mailpit among them) get it explicitly, as they run with a cleared environment; role scripts such as `fetch.sh` inherit it. |

## Production release actions

On app-prod, a production Instance's actions carry `"flavor": "production"` and act on its release containers in `<prefix>-releases` (`prepare-instance-<id>`, `instance-<id>-<sha12>`) and its files in `/var/lib/<prefix>/production/<id>/` (`live`, `upstream.caddy`, `.release/`):

- **`instance.create`**: the shared volume `instance-<id>-shared` and `upstream.caddy` with a 503 answer.
- **`instance.deploy`**: build in preparation, seal, clone and check the candidate, switch `upstream.caddy` under the routing lock (`.routing.lock`), check the public site, drain and stop the old live. Each phase resumes from `.release/operation.json`.
- **`instance.rollback`**: the stopped `old` serves again through the same switch.
- **`instance.release_read`**, **`instance.capacity_read`**: what serves, and the figures for the Gateway's capacity check.
- **`instance.destroy`**: every release container, the volume and the node's files.

Release containers share the default unprivileged ID map, so each release mounts the one shared volume.

Each release installs the Instance's Processes and Schedule timers disabled; the switch hands the running ones to the new live. `process.*` and `schedule.*` with `"flavor": "production"` act in the live release under the release lock (`.release/lock`).

## Actions on the role's services

- **`route.caddy_converge`** (app-dev, app-prod, websocket): the Gateway sends every Route the node serves. The agent writes one `sites/route-<domain>.caddy` per Route, stages the candidate configuration beside the live one, runs `caddy validate` as `<prefix>-caddy`, then swaps the files in, drops Routes that went and reloads `<prefix>-caddy`. A failed validation changes nothing. Other site files stay.
- **`database_server.create`, `database.create`, `database.destroy`, `database_user.create`** (database): SQL runs as `postgres` on the socket of `<prefix>-postgres` (`docker exec`), on stdin. Passwords reach the server only as SCRAM verifiers; each new login is checked by logging in over TCP with its password on stdin.
- **`websocket.registry_apply`** (websocket): refuses a snapshot of the same epoch with a lower revision than the node holds (`websocket.registry_superseded`), writes the snapshot, sends Reverb a revision hint on `/internal/orbit/registry-changed`, and confirms the change: HTTP `200` on a signed Pusher request when adding an app, both a fresh serving runtime report for that epoch/revision and HTTP `404` when dropping an app, or the fresh runtime report alone when no app check is given. It also keeps Reverb's listener for Instances, `sites/websocket-instances.caddy`: `reverb.<suffix>:8443` (the Gateway names it) bound to the node's private address and the Instance bridge's address, `tls internal`, rejecting `/internal/*` with `403` and proxying all other paths to Reverb. The answer carries the listener's addresses and the root certificate of Caddy's local authority, which attached Instances trust. The Gateway sends it to every websocket node at once.
- **`instance.connection_environment`** (app-dev): carries out `instance:database:add`/`remove` and `instance:websocket:add`/`remove` in one Instance container. The Gateway sends the container's whole access after the change: the servers it attached (address and port), the hosts lines (`reverb.<suffix>`) and the authorities it trusts. The agent writes the Instance's ACL and its NIC, Orbit's managed lines in `/etc/hosts` (ending ` # <prefix>`), `/usr/local/share/ca-certificates/<prefix>-<name>.crt` (then `update-ca-certificates`), and the container's composed `NO_PROXY`/`no_proxy` (`localhost,127.0.0.1,::1,<gateway>` plus attached server hosts and private hostnames) across Incus container config (`environment.NO_PROXY`/`no_proxy`), `/etc/systemd/system.conf.d/99-<prefix>-egress-proxy.conf`, `/etc/profile.d/99-<prefix>-egress-proxy.sh`, and live `systemctl set-environment`. It sets keys in `.env` with `orbit-host`'s `.env` editor (`dotenv_edit`, the one `dotenv_ensure` uses inside a container), removes only the lines whose SHA-256 of `KEY=value` the Gateway names, keeps the file's owner and mode, and after a `.env` or `NO_PROXY` change refreshes the Instance's active `<prefix>-*.service` units (clearing `bootstrap/cache/config.php` when `.env` changed). It answers key names only.
- **`instance.mailpit_setup`** (app-dev): sets up or repairs one running Instance's use of Mailpit. It starts `<prefix>-mailpit.service` if it stopped, converges the container's `<prefix>-mail-1025` and `<prefix>-mail-2525` sockets and their `systemd-socket-proxyd` services (to the bridge's address and `ORBIT_MAILPIT_SMTP_PORT`), checks that each answers with an SMTP greeting, and with `mail: mailpit` changes only the exact stock line `MAIL_MAILER=log` to `smtp`. A changed `.env` gets the same refresh as `instance.connection_environment`. `instance.create` sets up the same mail path. See `dev/mailpit-contract.md`.
