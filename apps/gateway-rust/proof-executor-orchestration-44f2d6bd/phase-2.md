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

For one managed no-op or one sleep, the fixture caller qualifies and leases the disposable target before calling `ExecutorProofOperation::startManaged`. Admission pins the private socket. A sleep also pins the Instance and its Node. The caller uses the stock signer, publisher and waiter, then calls `finish` or `abort` on the recorded Operation. Public executor diagnostics and the stock nested proof helper keep their existing PHP path.

Set `ORBIT_RUST_PROOF_VERIFY_EVALUATOR` or `ORBIT_RUST_PROOF_COMMAND_EVALUATOR` to the absolute path of the candidate binary in the isolated Gateway. Admission pins the evaluator in private state for standalone Verify and version-one Command children of Run. Both projections check the native run binding. PHP Command projection still owns the workspace error, partial batch history, parent settlement and group cleanup.

The earlier equal-base Run experiment continues to use its isolated [Run wiring](gateway-adapters/proof-run.patch) to capture the evaluator before queue dispatch. The evaluator accepts the history and path inventory from the completed PHP source check. It requires equal valid SHAs, no intervening commits and a valid unique path inventory.

## Proof scope

The paired report workflow compares stock and Rust reduction on identical synthetic report bytes. The paired executor workflow calls the managed PHP entry point and private Rust Unix listener with simulated waiter results, then compares durable SQLite settlement with PHP. Both workflows assert their fixture cleanup.

Native Verify requires a qualified standalone task copy. Native Command requires a qualified CI warm copy pair. The executor no-op and sleep require an enrolled disposable target pair, with swap-backed sleep fixtures for the power case. The nested preflight found none of these. The existing inner Instance was outside this proof scope.
