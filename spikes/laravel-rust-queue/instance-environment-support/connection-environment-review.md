# `instance.connection_environment` review

## Phase 1 audit

Reviewed against mission main `f9f06d2cb1` (#4490). This section supersedes capability claims at the historical draft pin. Delegated chart approval covers the documented scoped sequence and its qualification gates.

**Scope.** Running development container selected by ordinary env:sync, one stored key and one eligible managed web unit.

**Landed contracts.** Read the ACL with incus.acl.read (#4443), then merge the owned slice in Gateway and submit the full replacement with the observed ETag via incus.acl.ensure_etag. Bridge convergence (#4446) and guest dotenv (#4454) are landed. Confirm required features on the actual participating Nodes before selecting the Rust owner.

**Remaining dependencies.** Shared bridge endpoint ownership reconciliation, stock all-occurrence/reference/metadata guest dotenv edits, guest try-restart, and Laravel cache clear as the app account.

Use `orbit_nats::machine` for machine orders and receipts, `orbit_nats::subjects` for canonical bus names and `orbit_nats::events` for existing NATS notices. Preserve existing PHP event surfaces and persist the worker owner with the Operation and steps. Keep stock timeout, cancellation and reconciliation semantics.

**Stock proof.** [Swamp workflow](../swamp/instance/connection_environment/proof.yaml) and [fixture contract](../swamp/instance/connection_environment/CASE.md). Planned pending isolated fixture driver and native validation.

## Prior review

**Existing.** `docs/cli/env/connection-environment.mmd` at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`, blob `ae55169fb611b1dc8ea553690193de1c513e21e0`. Ordinary `env:sync` selects this kind through `StartInstanceEnvironmentSyncAction` when the Instance has a runtime row. `ContainerConnectionEnvironment` owns admission, placement and terminal key ownership. `operation-instance-connection-environment` runs `swamp/ansible/instance-connection-environment.yml`. The helper reconciles database, WebSocket and own-site paths, applies the private names and proxy environment, then merges only the admitted keys and conditionally refreshes the guest.

**Optimized.** `connection-environment.mmd` pins each independent observation and the execution boundary of each dependency. `incus.instance.read` and typed UFW tuple changes are available at the spike pin. `incus.acl.ensure` replaces a whole ACL under the ETag it reads itself. It takes neither the caller's observed revision nor an owned-rule slice. A read and guarded update that leave unrelated rules intact are open. Bridge owner reconciliation also remains open. `dotenv.ensure` is a host last-occurrence edit. The guest helper in `swamp/ansible/instance_env_keys.py` updates every matching simple occurrence, preserves reference values and exact unrelated bytes, rejects unsafe multiline changes and preserves the file's metadata and ACL. Neither guest `file.ensure` nor the nested sealed read proves that edit. `systemd.unit.restart_at` exists but it lacks `try-restart` semantics. A safe Laravel cache clear as the app account remains a separate dependency. See the pinned executor action registry and `docs/reference/executor.md`. No newer-main or open-PR behavior is assumed. The chart groups network work visually. The real call count will depend on owned resources and must enumerate each read, write and restart separately.

**Proposed native case `container-sync-sets-one-stored-key`.** Use equivalent active containers with a running managed web unit, one consumed `env:update` key and an unrelated hand-written key. Keep network paths stable. The ordinary `env:sync` call must admit this exact kind. Inspect the guest bytes, metadata, owned and pending key lists and the old and new active unit identity. Compare the stock refresh and public key-name-only result. Capture every real signed host order and matched receipt, including any network read, and elapsed time. This candidate leg stays blocked on the named guest edit and refresh semantics. Native runs remain pending.

The pinned Orbit renderer opened all 17 numbered draft explanations. Scratch placement passed `bin/docs-flows` and `bin/check-flows`.
