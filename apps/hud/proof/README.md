# Orbit HUD proof, 2026-12-07

Against the Gateway of the standing fan-out clone `omega-fixture` on Beast (runtime `8f67b2ab935f`, prefix `orbit`,
nodes `app-dev` and `app-prod`). The HUD server ran in the clone (`ORBIT_GATEWAY_URL=http://10.232.2.11:8080`,
`ORBIT_HUD_NATS_URL=nats://10.232.2.11:4222`, token read from the inner Gateway's env and never printed), and headless
Chromium (Playwright 1.65.2) on Beast opened `http://10.253.0.251:5207/` at 520×900, the width of Conn's side panel.
The relay used the Gateway's plain NATS port, so the shared fixture's NATS needed no WebSocket listener and no restart.
The HUD server was stopped and removed from the clone afterwards.

## Lists

| Screenshot | Section | Rows |
| --- | --- | --- |
| `01-overview.png` | Dashboard: nodes 2/2, Instances 2/2, Processes 4/4, running Operation with its phase bar, recent activity, Gateway | |
| `02-nodes.png` | Nodes with roles, online, health and "seen N s ago" | 2 |
| `03-instances.png` | Instances | 2 |
| `04-routes.png` | Routes | 2 |
| `05-processes.png` | Processes | 4 |
| `06-operations.png` | Operations | 36 |
| `07-activity.png` | Activity | 23 |
| `wide-overview.png` | Dashboard at 1280×800 | |

Every page showed **Live**: the page's NATS connection went through the relay and the Gateway's auth callout admitted
the bearer token.

## Live change without reload

The browser waited on Processes; then `POST /api/v1/processes/1/restart` (fixture Process `queue` on `app-dev`) ran in
the inner Gateway. The script took the Operation UUID from that answer and waited for that row in the open page:

```
operation 5c514e4c-90ba-438f-bb11-9b992fcadbf1 (process.restart) listed after 61 ms: process.restart app-dev 5c514e4c · just now running
operation finished after 754 ms: process.restart app-dev 5c514e4c · just now · took 707ms succeeded
same document: true (no reload); last event: operation.updated (4)
realtime=live
```

`live-processes-before.png`, `live-operations-during.png` (running), `live-operations-after.png` (succeeded),
`live-operation-record.png`, `live-processes-after.png`, `live-activity-after.png` (the new `process:restart` row
with its Operation link on top).

A second short run on the same clone, after the tab highlight fix, replaced `06-operations.png` (42 rows) and
`live-operations-during.png`. The restart (Operation `335dbc51`) was listed 302 ms after the click on Ops, and the
Ops tab shows active and whole in the same frame. The HUD server was removed again afterwards.
