# `instance.run_steps` review

## Phase 1 audit

Reviewed against mission main `f9f06d2cb1` (#4490). This section supersedes capability claims at the historical draft pin. Delegated chart approval covers the documented scoped sequence and its qualification gates.

**Scope.** Ordered Project setup list on a development checkout; includes the empty no-op and stopping at the first timed-out or failed member.

**Landed contracts.** The landed host actions remain resource primitives. None provides the stock Project-defined process invocation contract. Confirm required features on the actual participating Nodes before selecting the Rust owner.

**Remaining dependencies.** Approved scoped setup runner with account, cwd, environment, argument, deadline, replay and redacted receipt guarantees for nonempty lists.

Use `orbit_nats::machine` for machine orders and receipts, `orbit_nats::subjects` for canonical bus names and `orbit_nats::events` for existing NATS notices. Preserve existing PHP event surfaces and persist the worker owner with the Operation and steps. Keep stock timeout, cancellation and reconciliation semantics.

**Stock proof.** [Swamp workflow](../swamp/instance/run_steps/proof.yaml) and [fixture contract](../swamp/instance/run_steps/CASE.md). Planned pending isolated fixture driver and native validation.

## Prior review

**Existing.** `docs/cli/instance/setup.mmd` at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`, blob `2b6def5fc4027aa6c6fe51ec93a7aeb1fd6d78a4`. `InstanceSetupController` returns 202 for the setup phase. `StartInstanceStepListAction` admits the immutable Project list and non-root target. `InstanceStepListIntent` revalidates the capture, resolves Gateway-owned command aliases and renders exact invocation context. `workflow-operation-instance-setup-direct.yaml` runs one command per member with concurrency one and a deadline. `InstanceSetupProjection` maps the first failed member and the public result and projects setup state. Register can reuse setup member work under the register Operation.

**Optimized R2.** `run-steps.mmd` revalidates the admitted list before separating the two outcomes. An empty list projects `outcome=succeeded` and `no_op=true` with the stock setup state. It requires zero member invocations, orders and receipts. On a nonempty list, preserve the stock authorized programs, account, directory, environment, order, timeout and member result contract. The typed executor catalogue forbids command strings and has no eligible runner at the spike pin. This boundary is an open design decision. A future runner would need an approved identity, invocation, receipt and replay contract. Swamp executes the stock leg and drives the future proof.

The stock workflow discards command stdout at execution. It retains stderr in native history and the Gateway redacts it when reading the result for projection. Any future runner must discard stdout and settle the exposure of stderr and command details separately for its native history, receipts and the public result. Returning raw diagnostics through an executor receipt would introduce a new reader and retention surface. The two-member case and its individual terminal outcomes remain the sole planned native case.

**Proposed native case `setup-members-run-in-project-order`.** On each disposable active host checkout, configure two authorized unprivileged setup members. The first writes a fixture marker and the second checks it and writes the final marker. Use the ordinary setup request, follow the HTTP 202 Operation and check both observed effects, account, checkout, safe output and stock setup state. Record one real invocation per member, any signed orders and matched receipts of the eventual runner, and elapsed time. The Rust leg remains blocked on the approved execution contract. Native runs remain pending.

R1 remains at `27077a3606a48b42a6de82ccaf727edcb99466c9`, chart `1f174e7e6c6cf3e168f1f9ae59add83fcee181d3`, brief `56cbe8b405a94c48037197c9e341bf45ccc99d17`.

The pinned Orbit renderer opened all 12 numbered R2 explanations. Scratch placement passed `bin/docs-flows` and `bin/check-flows`.

## Phase 2 empty setup

The Rust family handler settles only a root, version 1 Operation bound to `instance.run_steps.empty_setup`. PHP admits the request and captures the Project configuration, target and execution account. The worker rechecks that capture and the empty list under the SQLite writer before atomically settling the Operation and clearing the setup failure and pending state. There are no machine steps, orders or receipts.

The [empty setup workflow](../swamp/instance/run_steps/proof-empty.yaml) exercises the stock PHP workflow and the Rust worker through separate private databases. The Rust fixture binds a queued PHP admission and delivers a start event at the PHP engine boundary, including duplicate delivery. Production owner selection and durable start publication for this plan remain integration work. The nonempty case still requires the approved setup runner.
