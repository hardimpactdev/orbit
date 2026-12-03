# `instance.sync_environment` review

## Phase 1 audit

Reviewed against mission main `f9f06d2cb1` (#4490). This section supersedes capability claims at the historical draft pin. Delegated chart approval covers the documented scoped sequence and its qualification gates.

**Scope.** Development host checkout with a single planned .env write, no testing database and no requested runtime refresh. Production and container dispatch are excluded.

**Landed contracts.** account.ensure with state group (#4453) converges orbit-env and verifies NSS internally, but returns only a change count. Use the group name in the writer and establish numeric GID equivalence for final readback. Confirm required features on the actual participating Nodes before selecting the Rust owner.

**Remaining dependencies.** Account-equivalent host file writer and link/ownership parity, numeric standalone group readback or equivalent comparison, and private content retention and cleanup decision.

Use `orbit_nats::machine` for machine orders and receipts, `orbit_nats::subjects` for canonical bus names and `orbit_nats::events` for existing NATS notices. Preserve existing PHP event surfaces and persist the worker owner with the Operation and steps. Keep stock timeout, cancellation and reconciliation semantics.

**Stock proof.** [Swamp workflow](../swamp/instance/sync_environment/proof.yaml) and [fixture contract](../swamp/instance/sync_environment/CASE.md). Planned pending isolated fixture driver and native validation.

## Prior review

**Existing.** `docs/cli/env/sync.mmd` at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`, blob `1df7ef93f59cc213e5188919c78ebcf0f2153c75`. Trace `StartInstanceEnvironmentSyncAction`, `NativeInstanceEnvironmentSync`, `NativeInstanceEnvironmentProjection` and `swamp/workflows/workflow-operation-instance-environment.yaml`. The host workflow ensures `orbit-env`, writes each planned file as the Instance account, sets the group without following a link, checks the file behavior's digest and refreshes the runtime only when planned. The candidate chart covers the development host checkout. The AppProd container branch uses `production-environment-sync` and a release-control receipt. A development container with a runtime row selects `instance.connection_environment` instead.

**Optimized R2.** `sync-environment.mmd` blocks before any private content upload or file write. Confirm `orbit-env` on the target through a typed NSS group ensure with a membership-independent identity readback, creating that exact system group only if absent. The spike has no such standalone group action. Separately require a writer that acts with the checkout account's permissions and preserves the stock link and ownership behavior, or a verified equivalent. The pinned privileged `file.ensure` guarded rename does not establish that equivalence. A preinstalled group does not remove either gate. Preserve the post-write digest, UID, group and mode check. The chart keeps a separate `file.read` per file unless the eventual writer receipt proves those same facts.

**Content exposure.** The stock workflow uses a temporary Swamp vault execution copy. The proposed EngineContent path at the spike pin stores clear bytes under a Node-scoped NATS KV key, with a one-hour server retention window and a root-only executor cache. Signed orders carry the digest. This protects the ordinary request, order and receipt bodies from clear values, but retains sensitive bytes in the bus and executor cache. Review must settle the acceptable readers, cache lifecycle, retention and deletion on terminal success or refusal before selecting that transport. A host with the required group and file features still waits on this decision. See `docs/reference/gateway-engine.md#content` and `apps/agent/crates/host/src/file.rs`. No newer-main capability is assumed.

**Proposed native case `development-host-sync-publishes-exact-env`.** Once the open contracts are resolved, use disposable host checkouts with `orbit-env` initially installed, a controlled existing `.env`, a current key-name observation and a stored key change. Use a project with no server test database. Call ordinary `env:sync`. After HTTP 202 and terminal success, compare exact digest, UID, group, `0640`, owned keys and public changed/runtime fields against stock. Confirm no testing file or runtime refresh ran. Separately count the group order and receipt, each actual write/read order and receipt, and content upload. Record elapsed time. Native runs remain pending.

R1 remains at `8c8bee2dbf012eeb66eed049cb50d0419d25913d`, chart `75d9d1cc235c435ace4a07deb067101703e4c0ba`, brief `bc5bd61a3fe3683a9884457a24b1f8f467ca3a7b`. R2 supersedes the unsupported group condition and privileged write.

The pinned Orbit renderer opened all 17 numbered R2 explanations. Scratch placement passed `bin/docs-flows` and `bin/check-flows`.
