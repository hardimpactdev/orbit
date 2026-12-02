# Conn Phase 2 implementation status

`src/families/conn_tasks/conn.rs` implements session selection and receipt classification for the two admitted revocation modes. The stock comparison uses the `conn-revocation-plan` Swamp behavior pinned by the approved briefs. The caller must supply a validated authenticated snapshot with timestamps normalized to milliseconds and an ordered slot for each provider reply. Failed transport and invalid replies have no boolean. A false boolean records a completed request with zero effect. A delivered pairing still needs a confirmed revocation, and cleanup can succeed with zero revoked sessions.

The module has no route registration function. The Phase 0 runtime has no Conn adapter for the authenticated access subscription, the bounded revoke requests, or the terminal owner hooks. Pairing revoke settlement also needs the held-session and push cleanup side effects, and Gateway cleanup needs revision-bound completion and owed-work advancement. The [component proof](../../swamp/conn/pairing_revoke/component-proof.yaml) checks selection and receipt semantics with synthetic provider data.

Pairing creation and held-session admission still need owner-bound secret storage and a provider dispatch boundary that distinguishes answered failure from uncertain issuance or redemption. Conn Server 0.7.0 cannot replay a lost pairing code or bearer. New work must preserve stock’s unknown-outcome behavior and its prohibition on repeating uncertain writes.

An existing-target launch still needs both private children. Inspect needs guest-equivalent authority and the admitted incarnation witness. Dispatch needs typed submit and exact-incarnation readback with the private payload retired before publication or recovery. Renewal needs a guest session issuer with a private result and uncertain-issue recovery. Restart needs the guest-scoped member guard and journaled restart.

Ordinary pairing and Gateway cleanup settle provider auth sessions. Managed-grant revocation stays on its separate JetStream target notice and configured Reverb paths. This slice emits no managed-grant notices.
