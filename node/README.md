# Node files

What the agent installs on a node. The agent embeds these files in its binary; `role.add` writes them with `{{name}}` placeholders filled, and runs the scripts with `sh -c`. Every name a role creates starts with `ORBIT_NAME_PREFIX` (`orbit` by default, `orbit-omega` on nodes shared with the running Orbit).

| File | Used by | Becomes |
| --- | --- | --- |
| `caddy/Caddyfile` | app-dev, app-prod, websocket | `/etc/<prefix>/caddy/Caddyfile`; sites go in `/etc/<prefix>/caddy/sites/*.caddy` |
| `systemd/caddy.service` | app-dev, app-prod, websocket | `<prefix>-caddy.service` |
| `systemd/websocket.service` | websocket | `<prefix>-websocket.service` |
| `scripts/fetch.sh` | all downloads | a pinned file in `/var/cache/<prefix>/`, checked by SHA-256 |
| `scripts/caddy-binary.sh` | Caddy | `/opt/<prefix>/caddy/<version>/caddy`, from Caddy's pinned `.deb` |
| `scripts/runtime-build.sh` | app-dev, app-prod, websocket | `/opt/<prefix>-runtime` and `/opt/<prefix>-production-runtime` |
| `scripts/reverb-release.sh` | websocket | `/opt/<prefix>/websocket` and its release folder |
| `scripts/postgres-up.sh`, `scripts/postgres-down.sh` | database | Docker container `<prefix>-postgres`, volume `<prefix>-postgres-data` |

## What each role installs

- **app-dev:** Caddy and the development runtime folder `/opt/<prefix>-runtime/current/` with `php/8.5/bin/{php,frankenphp}` (static PHP 8.5.13, FrankenPHP 1.13.5) and Composer 2.9.5.
- **app-prod:** Caddy and the production runtime folder `/opt/<prefix>-production-runtime/`.
- **database:** `docker.io` and PostgreSQL 18 in Docker, published on `127.0.0.1:<ORBIT_POSTGRES_PORT>`. The root password is generated on the node into `/etc/<prefix>/postgres/root.env` (0600) and passed to the first start only.
- **websocket:** Caddy, the development runtime folder, and Reverb (`hardimpactdev/orbit-reverb` at Orbit's pinned ref) on `127.0.0.1:<ORBIT_WEBSOCKET_PORT>`, run as the agent user `<prefix>`.
- **gateway:** nothing; the Gateway node's bootstrap installs the Gateway.

`role.remove` stops and removes what the role installed. Caddy and the runtime folders stay while another installed role uses them; the agent records installed roles in `/var/lib/<prefix>/agent/roles/`. The PostgreSQL volume and password stay unless the action has `"purge": true`. Apt packages and the agent user stay.

## Agent settings

| Variable | Default |
| --- | --- |
| `ORBIT_NAME_PREFIX` | `orbit` |
| `ORBIT_HTTP_PORT`, `ORBIT_HTTPS_PORT` | `80`, `443` |
| `ORBIT_WEBSOCKET_PORT` | `8790` |
| `ORBIT_POSTGRES_PORT` | `5432` |
