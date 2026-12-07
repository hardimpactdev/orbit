# Node files

What the agent installs on a node. The agent embeds these files in its binary; `role.add` writes them with `{{name}}` placeholders filled, and runs the scripts with `sh -c`. Every name a role creates starts with `ORBIT_NAME_PREFIX` (`orbit` by default, `orbit-omega` on nodes shared with the running Orbit).

| File | Used by | Becomes |
| --- | --- | --- |
| `caddy/Caddyfile` | app-dev, app-prod, websocket | `/etc/<prefix>/caddy/Caddyfile`; sites go in `/etc/<prefix>/caddy/sites/*.caddy` |
| `caddy/websocket-registry.caddy` | websocket | `sites/websocket-registry.caddy`: Reverb's registry endpoint on `127.0.0.1:<ORBIT_WEBSOCKET_PORT + 1>` |
| `systemd/caddy.service` | app-dev, app-prod, websocket | `<prefix>-caddy.service` |
| `systemd/websocket.service` | websocket | `<prefix>-websocket.service` |
| `scripts/fetch.sh` | all downloads | a pinned file in `/var/cache/<prefix>/`, checked by SHA-256 |
| `scripts/caddy-binary.sh` | Caddy | `/opt/<prefix>/caddy/<version>/caddy`, from Caddy's pinned `.deb` |
| `scripts/runtime-build.sh` | app-dev, app-prod, websocket | `/opt/<prefix>-runtime` and `/opt/<prefix>-production-runtime` |
| `scripts/reverb-release.sh` | websocket | `/opt/<prefix>/websocket` and its release folder |
| `scripts/registry-cert.sh` | websocket | the registry endpoint's self-signed certificate in `/etc/<prefix>/websocket-registry/` |
| `scripts/caddy-reload.sh` | websocket removal | reloads a running Caddy after the registry site went |
| `scripts/incus-install.sh` | app-dev, app-prod | Incus 7.0.2 (`incus-base`, `incus-client`) from Orbit's pinned packages, once |
| `scripts/instance-image.sh`, `instances/image-prepare.sh` | app-dev, app-prod | the Instance image `<prefix>-instance` in the project |
| `scripts/instance-host-remove.sh` | app-dev, app-prod | removes the project, then the bridge once unused |
| `instances/frankenphp.Caddyfile` | `instance.start` | `/etc/<prefix>/frankenphp.Caddyfile` in each Instance container |

## What each role installs

- **app-dev:** Caddy, the development runtime folder `/opt/<prefix>-runtime/current/` with `php/8.5/bin/{php,frankenphp}` (static PHP 8.5.13, FrankenPHP 1.13.5) and Composer 2.9.5, and the Instance container host (below) with the Incus project `<prefix>-instances`.
- **app-prod:** Caddy, the production runtime folder `/opt/<prefix>-production-runtime/`, and the container host with the Incus project `<prefix>-releases`.
- **database:** `docker.io` and PostgreSQL 18 in Docker (`postgres:18` at a pinned digest), published on `127.0.0.1:<ORBIT_POSTGRES_PORT>`, restart `unless-stopped`, data in the volume `<prefix>-postgres-data`. The root password is generated on the node into `/etc/<prefix>/postgres/root.env` (0600) and passed to the first start only.
- **websocket:** Caddy, the development runtime folder, and Reverb (`hardimpactdev/orbit-reverb` at Orbit's pinned ref) on `127.0.0.1:<ORBIT_WEBSOCKET_PORT>`, run as the agent user `<prefix>` with `orbit:reverb:start`. Reverb loads its apps from a registry endpoint over HTTPS and applies changes without a restart, as in Orbit. Orbit's Reverb pulls the Gateway; here the node's Caddy serves the snapshot the agent writes to `/var/lib/<prefix>/websocket-registry/snapshot.json` (`websocket.registry_apply`). The registry token (`/etc/<prefix>/websocket/registry.env`) and the revision-hint token (`notification.env`) are 0600 files systemd passes to Caddy and Reverb. The first snapshot is empty; the first one from the Gateway carries its epoch, so Reverb restarts once.
- **gateway:** nothing; the Gateway node's bootstrap installs the Gateway.

### The Instance container host

As Orbit's app-dev convergence prepares a Node:

- **Incus** from Orbit's pinned 7.0.2 packages. A node that already runs Incus keeps it.
- **Git** from the distribution: the node keeps each Instance's mirror. **zstd** too: Incus packs and unpacks an Instance transfer's export with it.
- **Pool** `<prefix>-instances` (`<prefix>-releases` for app-prod), ZFS or btrfs, so a copy is a clone. A real node needs the pool its operator made. A node inside a container makes a btrfs pool in `/var/lib/<prefix>/instance-pool` (`release-pool`). The operator makes that folder on a btrfs filesystem first: a btrfs mount, or a folder on a btrfs root.
- **Bridge** with NAT on the first free `/24` of `10.253.0.0/16`. When ufw is active on the node, the containers get DHCP and DNS from the bridge and their traffic is forwarded, through ufw rules commented `<bridge>-dhcp`, `-dns-udp`, `-dns-tcp` and `-forward`, as Orbit does for its container bridges. Removing the bridge removes these rules.
- **Project** with Orbit's restrictions: only that bridge, only isolated unprivileged containers, no VMs. Backups are allowed, because an Instance transfer moves the container as its `incus export`.
- **Default profile**: the root disk on the pool, `eth0` on the bridge, and the runtime folder mounted read-only at its own path (idmapped, or unshifted on a nested node). Every session gets the runtime folder's `PATH` and, with `ORBIT_INSTANCE_PROXY`, the HTTP proxy.
- **Image** `<prefix>-instance`, from `images:ubuntu/26.04` with Orbit's packages, the users `www-data` (FrankenPHP and Processes) and `agent` (2750, owner of `/srv/workspace`, passwordless sudo).

Each Instance is the container `instance-<id>`. A Project's default comes from the image and its `seed-<commit>` snapshot is the seed. Every other Instance copies the seed. The node keeps a bare mirror of each Instance's repository in `/var/lib/<prefix>/instance-repositories/<id>.git` and brings the branch into the container as a bundle.

`role.remove` stops and removes what the role installed. Caddy and the production runtime folder stay while another installed role uses them. The development runtime folder always stays, because the agent runs from it: each of its versions carries the running agent binary as `bin/orbit-agent`, and the version name ends with the first 12 hex digits of its SHA-256; the agent records installed roles in `/var/lib/<prefix>/agent/roles/`. The PostgreSQL volume and password stay unless the action has `"purge": true`. Apt packages and the agent user stay.

## Libraries the agent calls

The agent's whole actions call the executor crates ported from the old Orbit agent:

| Crate | Used for |
| --- | --- |
| `crates/incus` | Containers, snapshots, devices, commands in a container, the pool, bridge, project and default profile, through the Incus REST API on its socket |
| `crates/host` | Files, folders, links and units on the node and files inside containers (`incus file`), and the role lock `/var/lib/<prefix>/agent/roles.lock` |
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
| `ORBIT_INSTANCE_PROXY` | none: the HTTP proxy Instance containers reach the internet through, such as `http://10.253.0.1:3128` |

## Actions on the role's services

- **`route.caddy_converge`** (app-dev, app-prod, websocket): the Gateway sends every Route the node serves. The agent writes one `sites/route-<domain>.caddy` per Route, stages the candidate configuration beside the live one, runs `caddy validate` as `<prefix>-caddy`, then swaps the files in, drops Routes that went and reloads `<prefix>-caddy`. A failed validation changes nothing. Other site files stay.
- **`database_server.create`, `database.create`, `database.destroy`, `database_user.create`** (database): SQL runs as `postgres` on the socket of `<prefix>-postgres` (`docker exec`), on stdin. Passwords reach the server only as SCRAM verifiers; each new login is checked by logging in over TCP with its password on stdin.
- **`websocket.registry_apply`** (websocket): writes the snapshot, sends Reverb a revision hint on `/internal/orbit/registry-changed`, and checks the app over Pusher's HTTP API until Reverb serves or dropped it.
- **`instance.connection_environment`** (app-dev): carries out `instance:database:add`/`remove` and `instance:websocket:add`/`remove` in one Instance container. It adds or removes the proxy device `database-<port>` (the container's `127.0.0.1:<port>` to the node's, since PostgreSQL listens on the node's loopback only), sets keys in `.env` with `orbit-host`'s `.env` editor (`dotenv_edit`, the one `dotenv_ensure` uses inside a container), removes only the lines whose SHA-256 of `KEY=value` the Gateway names, keeps the file's owner and mode, and after a change removes `bootstrap/cache/config.php` and try-restarts the Instance's active `<prefix>-*.service` units. It answers key names only.
