# Paired Metrics exporter enable Gateway pass-through proof

Proves `PUT /api/v1/metrics/exporters/{node}` (`metrics:exporter:enable`) end to end through both Gateway owners:

- `stock-php` at the base commit (`612c134218`), using PHP admission and Swamp's `operation-metrics-exporter-enable` workflow.
- `rust` at the candidate commit, using `RouteRustFamily` Unix-socket pass-through to the keyless `orbit-gateway serve` listener, worker admission in `engine:worker`, and the Rust `metrics.exporter_preference` zero-step local plan over NATS.

Both legs verify peer/node-access refusals (HTTP and MCP), listener outage (HTTP 503 and MCP `metrics.gateway_unavailable`, 1 Activity each), missing/inactive/non-Linux/ineligible target refusals, Activity redaction, real admission and settlement (`{"node_id": 2, "status": "enabled", "preference_only": true}`), stored preference readback, replay over HTTP, MCP, and `/mcp/search`, idempotency conflict (`409`), PHP-FPM switchback replay, Reverb parity, and zero leftovers.
