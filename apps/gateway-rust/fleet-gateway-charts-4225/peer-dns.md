# Peer DNS reconciliation

The [R2 pair](peer-dns-r2.md) supersedes this historical design.

## Stock path

The public POST requires an active WireGuard caller with target access. Explicit Gateway artisan maintenance walks Nodes in ID order, compares SHA-256 of JSON [server, peer public key, domains] with the last succeeded intent and skips target-busy errors. Namespace changes schedule no pass. Policy requires active managed Linux, a non-record-only role, WireGuard and pinned SSH identities, and excludes VPN and Gateway roles. The selected server is Node override, then global setting, then VPN Node. It must be usable in the WireGuard subnet. The Gateway canonicalizes and sorts suffixes, removes descendants already covered, and refuses invalid or oversized policy. StartOperation admits target type **peer_dns** with both numeric IDs and pinned SSH intent. The action supplies no explicit lock key. Replay returns the existing Operation.

One stock Swamp run serially edits the managed PostUp, writes the root-owned 0600 marker, changes the live resolver policy on difference and checks both names under a 20 s probe. Successful projection is exactly server and domains. Failed or interrupted projection carries error_code. Writes completed before a later failure can remain. Node removal directly embeds the same workflow under its parent ID with each peer's SSH publication. Node converge has its own network phase and peer child. Neither is an independently admitted fleet.peer_dns Operation. Native doctor/repair uses different lock and rollback semantics.

## Replacement and owners

Select the signed path at admission for an already managed Linux peer with one canonical managed hook, compatible resolver, usable uplink and a rendered intent within the 4 KiB signed order limit. PHP keeps access, exact policy and replay. Rust Gateway owns the immutable owner, step and terminal projection. The WireGuard owner must provide a peer-configuration writer fence covering stock repair, removal and convergence through receipt reconciliation. Keep reconciliation outside the broad Node hold, as the earlier peer DNS decision requires. Per-order exclusion alone is insufficient. Distinct sweep admissions retain independent Operations.

Use a proposed signed wireguard.link.read to return only live public key and up state, plus a bounded managed-form and recovery-state read. Stock file.read supplies the digest without exporting private configuration. Extend file.line.ensure with a typed section plus literal value-prefix selector for exactly one existing managed line, guarded by from_sha256. First-field matching alone also matches unrelated PostUp statements. Stock file.ensure can write the explicit marker path with a digest-addressed blob, root ownership and 0600 mode. Proposed resolved.link.ensure compares and updates one link, preserves uplink policy, and reads back server, routing domains and default-route. Proposed resolved.query takes one name, uncached mode and a bounded deadline, returning answer and actual link. Neither accepts supplied commands. The executor owners are WireGuard, host file and systemd-resolved. The Gateway owns the operation order.

Match each authenticated receipt to the bound Node, resource, action and stable step key. Refresh nonces within expiry. Reconcile an unknown write against the journal and live state before advancing. Record the stock-compatible partial effects and service failure. Hold this scope until the shared fence and missing actions are proven. Other scopes retain stock selection before admission.

## Planned comparison · peer-dns-split-policy

Use equivalent disposable private Linux peers with one older canonical hook, an enrolled signed Node, a private gateway.orbit answer and a separate public resolver for example.com. Read the preceding state and submit one fresh-key POST per leg through ordinary PHP. Poll the returned Operation, assert exact server/domains, independent hook and marker bytes and mode, unchanged unrelated hooks and public resolver, and the live policy and uncached answer/link for both names. Candidate evidence adds ordered receipts and durable owner. Replay the same key and verify the same ID without new writes. Always clean up and independently check absence. Fixture and capabilities remain unqualified. Planned and unrun.

## Source pin

Stock commit 0517c52bf0120bfbaa7bc8259ae76aa00abf86a4. Existing chart 51a90534698649769d78f30138493679f24f3c1e, workflow e08c68bc43d3ecc750834759be55075dbaa64f26, ADR 0226 a8232455a73e061948dbe96a4a469a07e9095a67 and ADR 0248 9938e68496474036471f4206b9c73ea1ebf7bde9. See [Pins](pins.md) for executable sources.
