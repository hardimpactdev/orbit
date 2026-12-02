# Stock PHP proof for fleet.conn_server_rollout

This Swamp scaffold requires a fixture driver at `/home/orbit/mig-instance-fleet-proof/bin/fleet-conn-server-rollout` in the disposable nested Gateway. The driver and live fixture are pending.

Qualify a disposable explicit enrolled Linux x64 Node with a running Conn Server, stable current link and matching serving catalogue pin. Use a fresh fixture name with the prefix `mf-` and 24 random hex characters. The driver takes that name and a stage. Validate the name before using it. Create a private run directory, separate Gateway database and only run-owned resources. Record ownership before each creation so cleanup can run after partial setup. Verify the pinned PHP build and stock worker before admission.

- `create` provisions the fixture. `before` checks the preconditions independently of the Gateway.
- `request` sends one ordinary authorized `POST /api/v1/fleet/conn-server/rollout` to the disposable Gateway, with a fresh idempotency key where supported. Save the returned identity privately. `terminal` polls only that identity under a deadline shorter than Swamp's step timeout.
- `observe` checks the actual host and Gateway effects. Emit one exact assertion token per line only after its corresponding check succeeds. Keep raw HTTP, SSH, workflow output and all credentials out of Swamp stdout and stderr.
- `cleanup` is idempotent and removes only run-owned resources, including the private database and temporary credentials. Verify absence independently and emit exactly `leftovers=0`. Use an outer exit trap to invoke cleanup after an interrupted Swamp run.

Coordinate with the parent before shared fleet mutation. Hold `/run/lock/mig-instance-fleet-proof.lock` on the outer container across setup, run and cleanup. Keep disk use below 80% in both containers. Set `CARGO_TARGET_DIR=/home/agent/cargo-target` for builds. Persist only sanitized scenario, run, step, observations, timings and cleanup evidence.
