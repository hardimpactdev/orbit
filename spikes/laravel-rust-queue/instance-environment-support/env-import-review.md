# `instance.env_import` review

## Phase 1 audit

Reviewed against mission main `f9f06d2cb1` (#4490). This section supersedes capability claims at the historical draft pin. Delegated chart approval covers the documented scoped sequence and its qualification gates.

**Scope.** Ordinary host-checkout env:import in merge mode for one Instance-owned file. Production release control and guest ownership are excluded.

**Landed contracts.** The sealed host file.read range is available, and #4456/#4461 improve unrelated link and directory reads. The sealed range still hashes before enforcing a caller UID or whole-file limit. Confirm required features on the actual participating Nodes before selecting the Rust owner.

**Remaining dependencies.** Same-descriptor regular/nonlink expected UID and 1 MiB whole-file guard before reading or hashing, including growth checks and range identity.

Use `orbit_nats::machine` for machine orders and receipts, `orbit_nats::subjects` for canonical bus names and `orbit_nats::events` for existing NATS notices. Preserve existing PHP event surfaces and persist the worker owner with the Operation and steps. Keep stock timeout, cancellation and reconciliation semantics.

**Stock proof.** [Swamp workflow](../swamp/instance/env_import/proof.yaml) and [fixture contract](../swamp/instance/env_import/CASE.md). Planned pending isolated fixture driver and native validation.

## Prior review

**Existing.** `docs/cli/env/import.mmd` at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`, blob `586a582312a3a48581c1aef567d2ec881fa98ea2`. `StartInstanceEnvironmentImportAction` captures placement and replace policy. `NativeInstanceEnvironmentImportProjection` re-resolves placement before dispatch, verifies the copy's size and digest, imports under `InstanceEnvironmentOperationLock` and deletes the temporary vault copy. `swamp/workflows/workflow-operation-instance-env-import.yaml` stages on the Node, copies, removes the staged copy, stores the file in the vault and removes the local copy. The workflow's production-release control branch requires a separate target check and is outside this ordinary host-checkout draft.

**Optimized R2.** `env-import.mmd` requires a signed `account.read` receipt before any order for environment bytes. On the same opened file, the typed guard must enforce regular type, nonlink, expected UID and the whole-file 1 MiB limit before reading, hashing or sealing. Recheck the bound while streaming to handle growth. Each additional range repeats those guards and proves the same size and digest. The host form of `file.read` with `file.read_sealed` returns UID, digest and size alongside its sealed range, after the host has already read and hashed the file. It accepts neither expected UID nor a whole-file limit for that read. A late check cannot preserve the stock custody boundary. This same-file gate is blocked at the pin, including for the small fixture. The nested form omits UID and mode, so production/container ownership also remains open. See `apps/agent/crates/host/src/read.rs`, `docs/reference/executor.md#row-2-options` and main commit `5b44117593` (#4394), already contained in the spike source. The worker still needs the transactional import rules and encrypted persistence.

**Proposed native case `host-env-import-adopts-owned-file`.** Once the missing gate is available, on each disposable host-checkout fixture seed a small Instance-owned `.env` and one already stored key absent from the file. Call ordinary `env:import` without replace and require HTTP 202 and the terminal PHP-shaped result. Verify the fresh value was stored in the encrypted store, the unrelated stored key and host file digest stayed intact and raw values were absent from the returned Operation and workflow output. Compare PHP's staging and cleanup against Rust's one account order and one guarded signed sealed range for this fixture, with matching receipts and no copy left. Record order counts and HTTP 202 to first terminal read. Native runs remain pending.

R1 remains at `8d944f2d63a1d3b7d8520e0a0fdc18e685911fbd`, chart `ea908c362990d85edd76df5162ef106f6962ffd8`, brief `8f6c0acd3c06de12e7ef02d5d9ab1ae2c8cc252e`. R2 supersedes the concurrent read and late UID/size check.

The pinned Orbit renderer opened all 13 numbered R2 explanations. Scratch placement passed `bin/docs-flows` and `bin/check-flows`.

## Phase 2 stock rerun

The [sanitized stock evidence](../swamp/instance/env_import/evidence/php-stock-phase2.json) records a second passing run of the private host-checkout fixture. The sealed Node read at the migration base still hashes bytes before applying any caller-supplied UID or whole-file limit. Rust admission remains blocked for this fixture.
