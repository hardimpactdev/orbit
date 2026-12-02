# `instance.node_service_detach` review

## Phase 1 audit

Reviewed against mission main `f9f06d2cb1` (#4490). This section supersedes capability claims at the historical draft pin. Delegated chart approval covers the documented scoped sequence and its qualification gates.

**Scope.** Local container attachment with a distinct retained sibling listener. Host checkout record-only branch and remote attachments are outside this proof.

**Landed contracts.** ACL observation and expected-version replacement are available via incus.acl.read and incus.acl.ensure_etag. systemd.manager.ensure is host-only and #4463 try-restart cannot target the guest. Confirm required features on the actual participating Nodes before selecting the Rust owner.

**Remaining dependencies.** Revision-guarded guest file edits/deletes, standalone guest daemon-reload, guest try-restart and complete unit/link/listener checks. Remote detach adds bridge ownership, UFW and NO_PROXY work.

Use `orbit_nats::machine` for machine orders and receipts, `orbit_nats::subjects` for canonical bus names and `orbit_nats::events` for existing NATS notices. Preserve existing PHP event surfaces and persist the worker owner with the Operation and steps. Keep stock timeout, cancellation and reconciliation semantics.

**Stock proof.** [Swamp workflow](../swamp/instance/node_service_detach/proof.yaml) and [fixture contract](../swamp/instance/node_service_detach/CASE.md). Planned pending isolated fixture driver and native validation.

## Prior review

**Existing.** `docs/cli/instance/node-service-detach.mmd` at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`, blob `b594bb5c8794567af8da2148bf3cc28b2deadf60`. `DetachInstanceNodeServiceTargetAction` holds the environment lock and validates the attachment. The public controller always returns 202, including the immediate record-only host-checkout branch. `NodeServiceTargetOperation` captures the frozen container endpoint plan, keeps shared ports and deletes the attachment after successful terminal projection. `operation-instance-node-service` invokes the `node-service` tag of `swamp/ansible/instance-container.yml`. `swamp/ansible/instance_node_services.py` owns ACL reconciliation, socket guards, unit removal and retention checks.

**Optimized R2.** `node-service-detach.mmd` keeps the local attachment path and another retained port. It preserves activation and removal obligations before guest writes, requires successful guarded deletion receipts before reload, and explicitly repairs changed retained definitions. Pending activation, removal, pending removal or failed units can trigger daemon-reload. Failed units are reset when observed, pending retained services use try-restart and drifted retained sockets use enable `--now`. Stock withdrawal sets `probe=false`. Its final assert checks retained socket readiness without starting services just to probe them. Swamp asserts actual selected and sibling traffic independently in the proposed proof.

`incus.instance.read` and guest strict `systemd.unit.ensure` cover part of the composed plan and accept both unit suffixes. Full ACL observation and guarded scoped mutation, revision-guarded guest file mutations, standalone guest manager reload and complete listener and unit conflict readback remain open at the spike pin. `incus.acl.ensure` can replace the whole ACL. `file.ensure` with `at` rejects `from_sha256`, so a preceding read alone cannot enforce the deletion guard. Later main `3aba384349d2bb6c848e1dc2b8aba528b18d943f` adds host `systemd.manager.ensure` (#4451), and #4463's try-restart rejects guest `at`. These do not resolve the guest dependency. A remote attachment additionally needs shared bridge, UFW and `NO_PROXY` work. Counts follow actual guard, mutation and readback orders rather than row count.

**Proposed native case `detach-one-local-proxy-preserves-sibling`.** On each disposable active container, verify two local service attachments listen and forward distinct marker traffic. DELETE one through ordinary API. After HTTP 202 and the terminal Operation, require that attachment, its selected listener and unit files are absent, its owned ACL entry is gone, and the sibling still accepts and forwards the same bytes. Compare the public detached and retained port result to stock. Count actual orders and receipts and elapsed time. The Rust leg remains blocked on the named dependencies. Native runs remain pending.

R1 remains at `4bec614a99c3e985766fd76936f00d308e7ab4a8`, chart `8b3d437927d5e27702b83432ee37bd930b33c9d0`, brief `e9487679e474f316118012d302f375ae8628a0f5`.

The pinned Orbit renderer opened all 25 numbered R2 explanations. Scratch placement passed `bin/docs-flows` and `bin/check-flows`.
