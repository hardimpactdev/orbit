# Gateway family cutover

The enabled-family list switches admission for new Operations. Already admitted Operations keep their owner and drain through the same shared Gateway store. Start with firewall. Rehearse a second asynchronous family before enabling subsequent families one at a time.

## Current ownership

| Stream and source subjects | Durable and delivery subject | Current consumer |
| --- | --- | --- |
| `ENGINE`, filtered to `orbit.engine.start` and `orbit.engine.deadline` | `gateway-engine` → `orbit.gw.engine` | PHP `orbit:engine-consume` in the shared deployment. Rust `engine:consume` uses the same durable in the standalone fixture. |
| `RECEIPTS`, filtered to `orbit.receipts.*` | `gateway-receipts` → `orbit.gw.receipts` | The same PHP or standalone Rust consumer. The executor publishes to `orbit.receipts.<node>` via `orbit-nats`. |

Both durables use explicit acknowledgements. In the shared deployment, PHP also answers the Node auth callout. PHP looks up the Operation for each delivery. For a row marked `state.engine.owner=rust`, it forwards the event or receipt to the private Rust worker and acknowledges only after a confirmed transition and any required projection. A worker outage leaves the delivery eligible for redelivery. The authenticated Rust worker uses the shared database and does not subscribe to the two durables. Record broadcasts on `orbit.events.>` serve Gateway clients and are separate from engine work.

PHP schedules `ReconcileSwampOperations` every minute. It follows native Swamp runs, enforces Operation budgets, and wakes eligible engine plans. `ReconcileExecutorWakes` handles wake journal recovery. The PHP consumer also dispatches staged Rust firewall starts that use native Swamp. The private Rust worker recovers its owned firewall and Route engine graphs and host-control plans, including promotion of Rust Route target waiters. Its periodic pass publishes wakeups to the same engine stream. PHP leaves those recovery wakeups to Rust. The standalone consumer uses the same recovery pass, and `engine:reconcile` runs one explicit pass.

## Rollout

Phase 1 family switches select endpoints that start an Operation. PHP serves reads and endpoints that only write directly until phase 2. The Node and Gateway release route declarations limit their existing family middleware to Operation routes.

Keep PHP as the single authenticated subscriber and acknowledger. The owner recorded at admission governs delivery and recovery until settlement. Draining preserves each Operation ID, idempotency record, lock and execution state across the switch. Native Swamp runs continue through their PHP recovery path.

1. Rehearse firewall first, then an asynchronous family such as Route or Process. The Process host-control plans have a separate admission switch, `ORBIT_RUST_HOST_CONTROL`. Keep `ai_router.task_guard`, `instance.start`, `node.add` and `instance.fleet` on PHP.
2. Before enabling a family, verify both runtimes use the same Gateway store, both machine durables exist and PHP is their sole subscriber, and PHP can reach the Rust listener and worker sockets. Confirm both services restart automatically. Record the open Operations and pending acknowledgements for the rehearsal.
3. After the paired Reverb proof passes, set `ORBIT_RUST_DIRECT_BROADCAST=true` alongside `ORBIT_RUST_FAMILIES=firewall`. Rebuild the Laravel config cache, restart the Rust listener and worker, and reload the PHP ingress workers. Submit a fresh keyed write. Read its recorded owner from the Gateway store with `SELECT json_extract(state,'$.engine.owner') FROM operations WHERE id = ?`, binding the admitted Operation ID. Check worker delivery and use public Operation polling to verify the terminal result. Retry a pre-switch key and confirm it returns the original Operation ID.
4. To reverse admission, remove the family from `ORBIT_RUST_FAMILIES`, rebuild the cache and reload ingress. Keep the Rust engine socket, worker and direct broadcasts enabled until its admitted Operations settle. Verify a fresh write routes to PHP and watch both sets of admitted work through terminal settlement.

Watch the age of queued and running rows by recorded owner, lock release, pending acknowledgements and redeliveries on both durables, and unavailable worker errors. Match orders and receipts by Operation and step. Restart each runtime during the rehearsal, exercise an unrelated PHP family throughout, and require every admitted Operation to settle with one target effect.

### Gateway release admission

The `gateway` switch selects release deploy and rollback. Rust checks the caller and release intent. The private Rust worker invokes the Gateway PHP provider for agent delivery and GitHub Actions facts. The public listener receives the resulting release facts over the worker socket. Both routes use the release fence to admit one active release and evaluate repeated requests against current release state.

### Bodyless executor proof

The `executor` switch selects `POST /api/v1/nodes/{node}/executor/proof`. Rust validates the ordinary caller and input, admits the unkeyed Operation, and settles the result from the private signed-order provider. The provider receives only the admitted Operation ID and request ID over stdin.

For a multipart POST, PHP can consume the entity before Laravel receives the request. The relay carries the original content length in trusted Unix-ingress metadata and frames the request with the bytes PHP still has. Rust uses the original length to reject a non-empty multipart entity with the same 422 response as PHP. The public TCP listener ignores this metadata.
