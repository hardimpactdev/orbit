# Proof and Executor Gateway integration

The Rust code for these five kinds lives in `src/families/conn_tasks`. The
supported scopes are the managed one-order no-op and one disposable sleep,
the standalone Verify and assigned Command report reducers, and an explicitly
equal base and head for Run. The PHP front door and durable Swamp workflows
continue to own request admission and fleet work.

## Parent registration

Add the following to the shared `src/families/conn_tasks/mod.rs`.

```rust
mod executor;
mod proof;

pub(crate) use executor::register_private_routes as register_executor_proof_routes;
pub(crate) use proof::dispatch as dispatch_proof;
```

Expose `families::conn_tasks` as `pub(crate)` or re-export the two functions from
`families`. In `main`, call
`command.as_deref().and_then(families::conn_tasks::dispatch_proof)` and return
the exit code before boot. Add
`families::conn_tasks::register_executor_proof_routes(routing)` inside the
`private_route` Unix listener branch. Enable `serde_json` features
`unbounded_depth` and `preserve_order`. The report reader bounds depth to PHP's
512 level limit and preserves iteration order for associative arrays.

These operations have no generic engine registry entries. The supported
executor coordinator uses the existing PHP Reverb delivery, result listener
and waiter. Proof evaluation is local computation on evidence collected and
bound by PHP. Keep both executor endpoints off the public router.

## PHP caller

Copy [RustExecutorProof.php](gateway-adapters/RustExecutorProof.php) into
`App\Domain\Executor`. For the managed helper, capture
`state.executor_proof_owner = "rust"` at admission. Capture the qualified
sleep lease in `state.executor_power_fixture`, with
`scope = "fixture-sleep-one-order"`, numeric `node_id` and numeric
`instance_id`. The caller verifies disposable ownership before admitting
the row or sending the order. Call `start` with that row, check that it
remains open, use the stock signer, publisher and waiter exactly once, then
call `finish` with the stock waiter result. On a caught error call `abort`
for the recorded rust-owned row. Reload before sending. The result listener
continues to retain the first wire receipt, and terminal transitions use
the existing Operation notice outbox when that relay is configured.

Copy [RustProofEvaluator.php](gateway-adapters/RustProofEvaluator.php) into
`App\Domain\Proof`. The [Run wiring](gateway-adapters/proof-run.patch)
captures the configured evaluator path in the Operation before dispatch.
The queue job uses the stock trust, history and tree reads and the same
locked terminal write. The evaluator accepts the history and path inventory
from that completed PHP source check. It requires equal valid SHAs, no
intervening commits, and a valid unique path inventory.

Apply the [report wiring](gateway-adapters/proof-reports.patch) only to the
isolated candidate Gateway. In that checkout's `config/proof.php`, set
`rust_report_evaluators.proof_verify` or `rust_report_evaluators.proof_command`
to the absolute path of the candidate ELF.
The patch writes the private evaluator path into the initial Operation state
for standalone Verify and version-one Command children of Run. Each projection
checks the captured owner under the existing terminal guard and validates the
native run binding before calling the evaluator. PHP Command projection owns
the workspace error, partial batch history, parent settlement and group
cleanup. Missing or invalid evaluator output fails the selected Rust
evaluation.

## Proof scope

The paired Run workflow executes the ordinary CLI, keyed replay, Laravel
queue and final projection in isolated fixtures with a scripted GitHub
HTTP contract and generated credentials. The proof asserts the two results,
source call sequence, no copy or executor work, and isolated cleanup.
Run it with `swamp/proof/run/run-pair PATH_TO_BINARY`.

The [report reducer](../swamp/proof/report-parity/evidence/component-e456184dbb.json)
and [executor transition](../swamp/executor/gateway-parity/evidence/component-e456184dbb.json)
workflows passed in nested-gateway. The candidate binary used the
registration above in a temporary source tree over `e456184dbb`. The report
workflow used synthetic bytes. The executor workflow used simulated waiter
results against private SQLite and a Unix socket. Both workflows verified
fixture cleanup. Native Verify, Command, no-op and sleep require independent
observations of the runner or executor and fixture teardown.

The [parent-baseline inventory](nested-preflight-e456184dbb.json) found
no qualified disposable pairs. The shared app guest had no enrolled executor,
and its one existing inner Incus Instance was outside the proof scope. The
Gateway had no nested-fleet Project, task-owned Instance or warm proof copy. Native parity for the four operations
requires provisioning and qualifying those fixtures before either leg starts.
