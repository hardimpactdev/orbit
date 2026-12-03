# Phase 1 firewall rehearsal

From the Orbit instance that owns the disposable nested fleet, run the following command after the cutover rehearsal starts the candidate Gateway and executor.

```sh
incus exec nested-gateway -- python3 /home/orbit/orbit/apps/gateway-rust/swamp/rehearsal/firewall/run
```

The runner uses the service-packaging rehearsal's public FrankenPHP listener at `10.45.0.1:18080`, its SQLite store, the nested Reverb service, and managed Node 3 (`nested-app-dev`). Set `FIREWALL_REHEARSAL_HTTP_PORT` inside the Gateway for another HTTP listener. Enable the firewall family and all three engine kinds. The executor must advertise `ufw.ensure_rule`. The rehearsal uses the nested worker's pinned SSH connection to inspect UFW on app-dev.

Run this piece serially against an unclustered app-dev Node with ports 80, 49285 and 49286 free of firewall rules. It briefly pauses the nested engine consumer while the subscriber joins the new Operation channel. It restores the consumer before waiting for completion. To exercise shared ownership, it opens both protocols through the API, adds a temporary ingress assignment and public-route record, then removes the operator rule through MCP. It checks TCP and UDP separately and removes its fixture.

Each PASS line identifies the check. Mutation lines include the Operation ID, Rust owner, engine run handle and signed executor step. A failed assertion exits nonzero. The runner uses the existing panel-style subscriber for channel authorization and real WebSocket frames. Run it with shell output redirected to a file to keep the log.
