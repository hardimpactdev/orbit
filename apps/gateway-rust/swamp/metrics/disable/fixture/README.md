# Paired Metrics disable Gateway pass-through proof

Proves `DELETE /api/v1/metrics` (`metrics:disable`) end to end through both Gateway owners:

- `stock-php` at the base commit (`612c134218`), using PHP admission and Swamp's `operation-metrics-disable` workflow.
- `rust` at the candidate commit, using `RouteRustFamily` Unix-socket pass-through to the keyless `orbit-gateway serve` listener, worker admission in `engine:worker`, and the Rust `metrics.disable.r1` receipt plan over NATS.

Both legs run inside disposable systemd/Docker/Caddy/Reverb fixtures inside `nested-gateway`:

1. Enable Metrics first, write sentinel files into both owned Docker volumes and `/etc/orbit/metrics-fixture-unrelated`, and snapshot baseline Caddy.
2. Verify peer and node-access refusals (`10.44.0.3` `node_access.required`, `10.44.0.5` and `10.44.0.6` `peer.identity_unknown`) over HTTP and MCP (`metrics-disable`).
3. On the Rust leg, verify listener outage returns HTTP 503 (`metrics.gateway_unavailable`) and MCP `metrics.gateway_unavailable` with one Activity each.
4. Verify validation errors (`force` non-boolean, `purge_data=true` without `force=true`, unsupported top-level key with redaction marker, and `force=false` `metrics.force_required`).
5. Admit `DELETE /api/v1/metrics` (`{"force": true, "purge_data": false}`) over HTTP with an `Idempotency-Key`, observe terminal `succeeded` (`status: "removed"`, `ready: true`), fences released, and live host cleanup (0 containers, 2 volumes with 2 retained sentinels, protected credential retained, `/etc/orbit/metrics` and `/etc/caddy/orbit-metrics-cert-current` absent, `metrics.orbit` withdrawn from Caddy and TLS, baseline Caddyfile and unrelated AI Router collector site preserved, `https://gateway.orbit/up` 200, unrelated sentinel retained, UFW rules cleared, exporter removed, exporter directories retained).
6. Verify idempotent replay over HTTP, MCP (`metrics-disable`), and `/mcp/search`, idempotency conflict (`409`), and repeated disable after removal (`422 node.role_conflict`).
7. On the Rust leg, reload PHP-FPM with `ORBIT_RUST_FAMILIES=''` and verify switchback replay bypasses the running listener.
8. Compare terminal result, host state, extension site SHA-256, Reverb operation lifecycle (`["queued", "running", "succeeded"]`), and Activity events across both legs, and verify zero leftovers.
