# Stock PHP database proofs

Run these workflows as `orbit` on the disposable nested Gateway, using its existing Swamp Club authorization and Gateway CA. They use the ordinary PHP HTTP routes and the Gateway's existing worker setup. The helper uses the Gateway's pinned SSH host keys to check Docker run identity and remove each fixture's retained volume. HTTP responses stay in memory and the helper emits only fixed observations and public Operation IDs and error codes.

Initialize a private Swamp repository on that Gateway. Install each `proof.yaml` in its `workflows/` directory as `workflow-phase1-database-<case>-stock.yaml`, where case is `read`, `write` or `update`. Place `stock.py` in the same private repository. Use a fresh fixture name per run and reserve a different free port on the chosen guest for each concurrent proof. The workflow inputs for app-dev are:

```json
{
  "base": "https://10.45.0.1",
  "ca": "/home/orbit/.orbit/ca/root.pem",
  "fixture": "p1db-r-0123456789ab",
  "guest": "nested-app-dev",
  "helper": "/absolute/proof-repository/stock.py",
  "lease": "/absolute/proof-repository",
  "node": 3,
  "port": 42731
}
```

Generate the 12 hexadecimal digits with `openssl rand -hex 6`. Use the fixture prefix `p1db-w-` for write and `p1db-u-` for update. For app-prod use `nested-app-prod` with Node 4.

```sh
export SWAMP_API_KEY_FILE="$HOME/.config/swamp/api-key"
swamp workflow validate --repo-dir "$repo" --no-telemetry
swamp workflow run "phase1-database-$case-stock" --repo-dir "$repo" \
  --input-file "$inputs" --timeout 15m --no-telemetry --json
```

The final job removes the resources named by its lease after setup or the contract check finishes. If the runner itself is terminated, wait for the fixture's outstanding Gateway Operations to settle and rerun `python3 "$helper" cleanup "$case"` with the original workflow input values in `BASE`, `CA`, `FIXTURE`, `GUEST`, `LEASE`, `NODE` and `PORT`. A successful cleanup reports `left=0`.

## Paired candidate admission

Install each `paired.yaml` as `workflow-phase2-database-<case>-paired.yaml`
in the private Swamp repository. Keep the fixture inputs above and add
`candidate_socket` with the absolute path to the disposable Rust Gateway Unix
socket. Run `phase2-database-<case>-paired` as `orbit`. The socket must serve the
database routes with the private Gateway ingress middleware and use the same
nested Gateway SQLite database as PHP. The listener and Swamp runner must be
able to access the private socket as `orbit`. With the three database modules
registered in the spike runtime, start a separate listener from the private
Swamp repository. `SPIKE_FIREWALL_SOCKET` enables the runtime's private peer and
fingerprint middleware on the default route registry.

```sh
export HOME=/home/orbit SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
DB_DATABASE="$HOME/.orbit/gateway.sqlite" SPIKE_NATIVE_DB="$repo/native.sqlite" \
  SPIKE_FIREWALL_SOCKET="$repo/candidate.sock" /absolute/path/to/candidate serve
```

The workflow runs the stock request first and then sends a candidate request
with a new idempotency key directly to the Rust ingress. It checks unknown-peer
denial, repeats the authorized attempt, and verifies the Operation count,
connection, Docker run and (for write) table rows. The expected candidate
result is HTTP 409 `database.executor_unavailable` with an unenrolled or
unsupported executor. The same candidate also replays the exact PHP-created
Operation for the stock key and returns HTTP 409 for conflicting input. Cleanup
still runs after a failed candidate assertion.

## Public ingress rejection proof

Install `public-ingress.yaml` in a disposable Swamp repository on
`nested-gateway` and provide its sibling `public-ingress.py` as `helper`.
Use a fresh absent `db-public-<16 hex digits>` slug. The proof makes no
fixture writes.

Run three isolated PHP listeners from the Gateway's `public/index.php`
with stock settings, with all three `ORBIT_RUST_DATABASE*_SOCKET` settings
pointed to the private Rust listener, and with the same settings pointed to
an absent socket. Pass their URLs as `stock`, `candidate`, and
`missing_socket`. Bind the PHP listeners to the nested Gateway WireGuard
address so the stock access middleware can resolve the fixture peer. Remove
the listeners, socket, and disposable repository after the run.

All ten absent-target or invalid-input requests must return the same public
status and code on stock and routed PHP. The missing-socket control proves
that the two absent-target database server mutations reach their family
listener. The other eight requests are rejected in PHP before they can
contact the listener.
The proof covers rejection only.

## Signed public PHP and Rust proofs

Use the [signed proof runner](../../database_server/close/README.md) with scenario values `read`, `write`, or `update`. Each run needs its own three nested Gateway ports. The stock and selected HTTP ports minus 10000 are the two fixture database ports on app-dev. The runner generates a disposable executor recipient for each scenario. The catalog read also uses a separate Gateway recipient pair for its sealed result.

The runner stages the tracked `read/signed.py` helper as `$STAGE/connection.py` and stages `read/stock.py` alongside it. The workflow invokes that staged helper for stock, candidate, comparison, and teardown.

The Swamp jobs call both public listeners, poll the public Operation, and check keyed replay and result parity. Table listing asserts current-schema order. The same read proof checks stock PHP ownership and response parity for connection list and detail, schema, table description, read SQL, and valid write SQL outside the Rust assignment shape. The row update checks a matched unchanged value, a missing primary key and the final rows through a separate PHP read. The Valkey update checks the connection record and exercises rejection of an index beyond the live bound. Every scenario verifies the exact Docker run stayed in place and that the Rust Operation recorded the expected signed-order receipts. The final job removes both fixtures before the runner shuts down the private services.
