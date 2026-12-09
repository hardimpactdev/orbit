# Slice 3 proofs on Beast

Run from the repository root on Beast as a user with access to the Incus socket. Use Bun 1.4 and the system trust store for the six development HTTPS routes. The checks use the standing Gateway at `http://10.44.0.7:8452` and its NATS listener at `ws://10.44.0.7:8453`.

```sh
(
  proof_bun="$HOME/.bun/bin/bun"
  proof_home=$(mktemp -d /fast/scratch/orbit-slice3.XXXXXX) || exit 2
  trap 'rm -rf -- "$proof_home"' EXIT
  cd apps/hud || exit 2
  env HOME="$proof_home" VP_HOME="$proof_home" "$proof_bun" install --frozen-lockfile || exit 2
  env HOME="$proof_home" VP_HOME="$proof_home" "$proof_bun" run ./proof/slice3/run.ts > "$proof_home/results.json"
  proof_status=$?
  cat "$proof_home/results.json"
  exit "$proof_status"
)
```

The runner emits JSON and exits `1` for any failed check. [results.json](results.json) contains the captured run with individual outcomes and request IDs. The runner is tied to the standing Beast development Instances and domain names. The requested `data/slice-3.json` is absent from `origin/main` at `20131d7a`. The checks follow the five proof scopes in the request.

## Checks

| Area | Live assertions |
| --- | --- |
| HUD | `GET` list and show for nodes, Instances, Routes, Processes, Operations and Activity. Checks required fields, list/show record identity and two pages. |
| Activity | Default page size and order, lean list, detailed show, invalid and missing IDs, cursor exhaustion, validation errors for each query control, and positive and negative filter matches for `since`, target type and ID, caller node, command, status and request ID. Checks both inclusion and exclusion of a sampled successful read. |
| Realtime | Same-origin `POST /api/v1/realtime/auth` returns `200`, `no-store` and a 15-minute grant. Cross-origin returns `403 peer.origin_forbidden`. Discovery returns the listener, wildcard and 15 types. The HUD's NATS client subscribes with the grant, waits for NATS to acknowledge the subscription, issues a harmless absent-node `GET`, and matches the live `omega.events.activity.created` event and stored Activity by request UUID. |
| Beast | Checks the six default and feature Instances and Routes, Incus power, HTTPS `/` and `/up`, the same-origin Vite client and its advertised WSS HMR path. HMR evidence is the `vite-hmr` subprotocol and `connected` frame. An edit-driven update would require a guest file change. The loopback tunnel directs the six route names to Beast while preserving TLS hostname and chain verification. |
| Seeds | Checks each default's Incus seed snapshot and the matching clean manifest inherited by its existing copy. Inspects those copies for database and Reverb keys and Laravel's cached configuration. Credential inspection covers the standing copies. |
| PostgreSQL | Confirms each default's database attachment to `beast-pg` and reads the PostgreSQL 18 catalog and Laravel migration ledger through the Gateway. The SQL requests specify `write: false` and confirm `transaction_read_only=on`. For `nckrtl`, reads the retained SQLite file into memory and compares application table names, migration names and retained page IDs. `conn-radar` and `treadmill-website` are schema and migration-ledger proofs. |
| Egress | Runs a one-shot HTTP probe from each allowlisted `omega-instances` guest using its configured proxy. Checks `10.253.2.1:3128`, public `CONNECT 200` and HTTPS `200`, and `403` for a loopback CONNECT forced through the proxy. The in-guest HTTP client is `curl`, launched directly through Incus with isolated tool homes. |

The checks use read-only Incus metadata and file requests, HTTPS reads, WebSocket handshakes, a short-lived realtime grant and read-only SQL. The absent-node reads create ordinary Activity audit rows. The runner keeps grants, HMR tokens and `.env` values in memory and records only assertion evidence. Waits are event-driven with deadlines.

## References

- The activity-routing cases in `hardimpactdev/orbit` at `feat/gateway-rust-migration` and the panel review contracts `review/first-pass/activity/{list,show}.json` informed [run.ts](run.ts). The harness carries forward HTTP list/show, filtering and audit assertions using the current response shape.
- The [HUD API contract](../../../../dev/hud-api.md) and the database and Vite decisions in the [architecture charter](../../../../docs/design/architecture-charter.md) informed [beast.ts](beast.ts) and the NATS proof. The code reuses the HUD's pinned NATS client, reads standing Instance records, and verifies migration evidence where it exists.
- `scripts/check-endpoint.ts` and `scripts/mig-proof.sh` in the panel reference repo use the old proof runner and clone setup. The live checks run directly from Bun and use standing data so they can be repeated without a fixture reset.
