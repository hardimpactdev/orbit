# Orbit HUD

The live fleet panel for Orbit: nodes, Instances, Routes, Processes, Operations and activity, updated as the Gateway
records each change. It runs as a Conn right panel (`conn-panel.json`, id `orbit-hud`) or as a page in any browser.
It only reads; it starts nothing.

```
browser / Conn panel ── GET allowlisted reads ───> server.ts ── WireGuard peer ──> Gateway API
                    ├── POST /api/v1/realtime/auth -> server.ts ── WireGuard peer ──> Gateway API (15 min grant)
                    └── ws /realtime ────────────> server.ts ── CONNECT + grant ───> Gateway NATS (WebSocket)
```

The HUD reads the lists of `dev/hud-api.md`, then subscribes once to `<prefix>.events.>` and replaces each record
an event names. After a reconnect it loads the lists again, because events have no replay. While the subscription is
down it loads the lists every 30 s. The lists are cached in IndexedDB per HUD origin and paint before the network
answers; a service worker caches the page shell.

The page's place (section and open record) lives in the URL hash. A tab click, a panel tool, a link, the record's
back button and browser back/forward all move it the same way, so the highlighted tab is always the section shown.
The highlight moves at once, and the tab strip scrolls the active tab into view.

`server.ts` runs on a node the Gateway recognizes by its WireGuard peer address. It forwards only `GET` and `HEAD`
of the reads listed in `apiAllowlist.ts` (the lists of `dev/hud-api.md`, one Operation, one Process's logs and the
realtime settings) plus same-origin `POST /api/v1/realtime/auth` requests (which mint a 15-minute peer-bound NATS
WebSocket grant). Any other path under `/api/` answers `403 hud.path_forbidden` and never reaches the Gateway, so the
HUD cannot be used to read tokens or credentials. Because the HUD speaks with its host's identity, `/api/*` and `/realtime`
also require a `Host` that names this HUD: `127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`, `HOST` when it is one
address, or `ORBIT_HUD_ORIGIN`'s host. Any other `Host` answers `403 hud.host_forbidden`, so a DNS-rebound name cannot
reach the Gateway. Browser reads from another site (`Sec-Fetch-Site` other than `same-origin`/`none`, or a foreign
`Origin`) answer `403 hud.origin_forbidden`. It relays `/realtime` WebSocket frames to the NATS WebSocket listener. The Gateway's NATS auth callout gives
that connection subscribe-only access to record events until the grant expires.

## Run it

```sh
bun install
bun run build
ORBIT_GATEWAY_URL=https://<gateway>:8080 bun run serve     # http://127.0.0.1:5207
```

| Variable | Default | Meaning |
| --- | --- | --- |
| `ORBIT_GATEWAY_URL` | required | The Gateway's API origin. Run the HUD server on a host admitted by WireGuard peer address. |
| `ORBIT_HUD_ORIGIN` | loopback origins | The HUD's public origin when a reverse proxy changes the request scheme or host. `/api/*` and `/realtime` accept only its host and origin plus the loopback names. |
| `ORBIT_HUD_NATS_URL` | the Gateway's `realtime:show` `url` | Where the relay connects: a `ws://` or `wss://` NATS WebSocket listener. |
| `HOST`, `PORT` | `127.0.0.1`, `5207` | Where the server listens. |

The relay needs a NATS to reach: the Gateway's `ORBIT_REALTIME_URL` with a NATS WebSocket listener (see
`dev/hud-api.md`), or `ORBIT_HUD_NATS_URL`. Without either the HUD loads the lists every 30 s and shows "Polling".

For development, keep `bun run serve` running and start `bun run dev` (Vite on port 5208). Vite forwards `/api` and
`/realtime` to the server on 5207 (`ORBIT_HUD_SERVER` to change it). Start the server with
`ORBIT_HUD_ORIGIN=http://localhost:5208` so it accepts the Vite page's host and origin.

## In Conn

Conn loads the panel from the running HUD server. Add a panel to the Orbit Conn Profile's `panels` with id
`orbit-hud` and `url` `http://127.0.0.1:5207`, or link this folder with `bun run install:conn` and point the panel's
route at the server with `panel_set_route(panelId: "orbit-hud", url: "http://127.0.0.1:5207")`. The panel has three
tools for agents: `orbit_navigate` (section and filters), `orbit_inspect` (open a node, Instance, Route, Process or
Operation) and `orbit_refresh` (load again and summarize).

## Check

```sh
bun run typecheck && bun test && bun run build
```

`proof/` holds screenshots from a run against a fan-out clone's Gateway (`proof/README.md`).

The node inspector shows the Gateway's last heartbeat and last state report separately. It reads
`GET /api/v1/nodes` when you open a node or refresh. With realtime connected, the HUD refreshes
just the node list every 10 seconds while a node inspector is visible. Authorized list responses include item-level
drift. The HUD keeps that detail in memory and discards it when a node update carries only a summary
or the list read fails. The timestamps age while the drawer stays open. The inspector explains the
Gateway health result from the list read and hides old report-based item differences after 75 seconds.
