# Orbit HUD

The live fleet panel for Orbit: nodes, Instances, Routes, Processes, Operations and activity, updated as the Gateway
records each change. It runs as a Conn right panel (`conn-panel.json`, id `orbit-hud`) or as a page in any browser.
It only reads; it starts nothing.

```
browser / Conn panel ── GET /api/v1/* ──> server.ts ── + bearer ──> Gateway API
                    └── ws /realtime ───> server.ts ── CONNECT + token ──> Gateway NATS (WebSocket or plain port)
```

The HUD reads the lists of `dev/hud-api.md`, then subscribes once to `<prefix>.events.>` and replaces each record
an event names. After a reconnect it loads the lists again, because events have no replay. While the subscription is
down it loads the lists every 30 s. The lists are cached in IndexedDB per HUD origin and paint before the network
answers; a service worker caches the page shell.

The page's place (section and open record) lives in the URL hash. A tab click, a panel tool, a link, the record's
back button and browser back/forward all move it the same way, so the highlighted tab is always the section shown.
The highlight moves at once, and the tab strip scrolls the active tab into view.

`server.ts` holds the Gateway's token. It forwards only `GET` and `HEAD` under `/api/`, and adds the token to the
page's NATS `CONNECT` on `/realtime`, so the page never holds a secret. The Gateway's NATS auth callout gives that
connection subscribe-only access to record events.

## Run it

```sh
bun install
bun run build
ORBIT_GATEWAY_URL=https://<gateway>:8080 ORBIT_TOKEN=... bun run serve     # http://127.0.0.1:5207
```

| Variable | Default | Meaning |
| --- | --- | --- |
| `ORBIT_GATEWAY_URL` | required | The Gateway's API origin. |
| `ORBIT_TOKEN` | required | The Gateway's API bearer token. Put it in the environment, never in an argument. |
| `ORBIT_HUD_NATS_URL` | the Gateway's `realtime:show` `url` | Where the relay connects: a `ws://` or `wss://` NATS WebSocket listener, or `nats://host:port`, the plain NATS port, as a native client does. |
| `HOST`, `PORT` | `127.0.0.1`, `5207` | Where the server listens. |

The relay needs a NATS to reach: the Gateway's `ORBIT_REALTIME_URL` with a NATS WebSocket listener (see
`dev/hud-api.md`), or `ORBIT_HUD_NATS_URL`. Without either the HUD loads the lists every 30 s and shows "Polling".

For development, keep `bun run serve` running and start `bun run dev` (Vite on port 5208). Vite forwards `/api` and
`/realtime` to the server on 5207 (`ORBIT_HUD_SERVER` to change it).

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
