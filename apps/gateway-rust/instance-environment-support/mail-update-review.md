# `instance.mail_update` review

## Phase 1 audit

Reviewed against mission main `f9f06d2cb1` (#4490). This section supersedes capability claims at the historical draft pin. Delegated chart approval covers the documented scoped sequence and its qualification gates.

**Scope.** Active running development container with an eligible unit, plain mailer line, and a scoped Mailpit endpoint; preserve conflict skips.

**Landed contracts.** ACL read/ETag write (#4443), bridge convergence (#4446), listener reports (#4459), and guest file.line.ensure_at (#4455/#4465) are available. Listener reports do not establish the full private guest guard. Confirm required features on the actual participating Nodes before selecting the Rust owner.

**Remaining dependencies.** Full guest unit/link/listener ownership observation, shared bridge ownership reconciliation, exact mailer edit semantics, durable guest activation obligations, guest try-restart and app-account cache clear.

Use `orbit_nats::machine` for machine orders and receipts, `orbit_nats::subjects` for canonical bus names and `orbit_nats::events` for existing NATS notices. Preserve existing PHP event surfaces and persist the worker owner with the Operation and steps. Keep stock timeout, cancellation and reconciliation semantics.

**Stock proof.** [Swamp workflow](../swamp/instance/mail_update/proof.yaml) and [fixture contract](../swamp/instance/mail_update/CASE.md). Planned pending isolated fixture driver and native validation.

## Prior review

**Existing.** `docs/cli/instance/mail-update.mmd` at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`, blob `c2a19497ac09120e108f3da03cc9a7ad3a9290a4`. `DevelopmentMailUpdate` captures the running development placement, Mailpit endpoint and eligible FrankenPHP and Laravel queue units. `operation-instance-mail-update` dispatches `swamp/ansible/instance-mail-update.yml`. `instance_mail.py` inspects foreign units and port owners, then reconciles the bridge and ACL and activates the two guest socket pairs. `instance_mail_line.py` applies the exact mailer line. The line-change-only refresh is in `tasks/instance-mail-line.yml`.

**Optimized R2.** `mail-update.mmd` keeps the stock inspection skip ahead of any bridge or ACL work. Unit-file guards can overlap, with stock conflict precedence. The successful branch completes bridge convergence before the scoped guest ACL and both before guest writes. It preserves the Node helper's activation obligation, written before changed files and cleared only after successful activation or an already-ready install state. Changed or pending services use try-restart. Enable only unlinked sockets, observe readiness, then start only sockets still unready. When nothing changed, nothing is pending and there is no socket drift, stock calls no install. Count actual actions and orders by resource when measured. The pending-state row and diagram grouping add no calls on their own.

Guest reads at the spike pin lack the full unit, effective-link and live listener-owner guard. `systemd.unit.ensure_at` accepts strict `.socket` orders but does not prove those observations. The owned bridge and ACL guard, exact guest mailer line with metadata preservation, app-account preparation and safe Laravel config clear, and guest try-restart remain open. Later main `3aba384349d2bb6c848e1dc2b8aba528b18d943f` has guest `file.line.ensure_at` (#4455, #4465). Its generic selector does not establish this mailer edit's exact behavior. The invocation-bound try-restart added in #4463 rejects `at`, so it cannot serve this guest step.

**Proposed native case `development-mail-delivers-through-socket`.** Start each running disposable development container with no foreign listener and a known plain mailer line. POST the public update and follow HTTP 202 to terminal. Verify the app can deliver a unique disposable SMTP marker to the scoped Mailpit endpoint, both guest listeners are owned, the exact unrelated `.env` bytes stay and an eligible running unit refreshes only if the line changed. Compare the public status, mail ports and line outcome to PHP. Count each signed call and receipt and time to terminal. The Rust leg remains blocked on the named capabilities. Native runs remain pending.

R1 remains at `e29a6186cb06cb438b957d91470a445daf77ca8f`, chart `3d280b1a4499aaf7b52fd605b2377d0bd4e7bbda`, brief `b521a8d7100630e837c861831bd02d5c5c7f3166`.

The pinned Orbit renderer opened all 24 numbered R2 explanations. Scratch placement passed `bin/docs-flows` and `bin/check-flows`.
