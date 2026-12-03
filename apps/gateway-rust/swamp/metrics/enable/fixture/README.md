# Metrics enable pass-through proof

Runs the paired Swamp workflow `metrics-enable-gateway-paired` inside `nested-gateway`:

- **stock-php**: stock Gateway (`POST /api/v1/metrics`) over PHP-FPM + native Swamp `operation-metrics-enable`, with Reverb realtime capture.
- **rust**: keyless Rust public listener (`orbit-gateway serve` on `ORBIT_RUST_SOCKET`, `ORBIT_RUST_FAMILIES=metrics`) forwarding admission to `orbit-gateway engine:worker` (`ORBIT_RUST_RECEIPT_PLANS=metrics.enable,metrics.disable`, `ORBIT_RUST_DIRECT_BROADCAST=true`) and executing via `orbit-agent` over NATS, with Reverb realtime capture.

Both legs verify peer/access refusals over HTTP and MCP, strict validation and Activity redaction, real Metrics enable (Grafana login, Prometheus readiness, node-exporter and cAdvisor targets, `https://metrics.orbit/`, 2 owned containers, 2 owned volumes, Caddyfile with preserved AI Router extension site), HTTP and MCP (`metrics-enable` + `/mcp/search`) replay and conflict, domain role conflict, exactly one Activity per request, Reverb event parity, and on the Rust leg: listener outage (HTTP 503 + MCP `metrics.gateway_unavailable` + 1 Activity each) and PHP-FPM switchback (`ORBIT_RUST_FAMILIES=''`) replay.
