# conn.pairing_revoke

[Chart](pairing-revoke.mmd) · R1 · blob `f484b41eee863ff1eaa8359636e12802b8c97599`

## Approved chart scope

Explicit and implicit selection, held withdrawal, exact session/link receipt validation, and PHP completion effects. Managed-grant revocation is a separate API and state machine.

No signed host action. Candidate needs a trusted, bounded Conn session-list and revoke transport with PHP selector and receipt classification.

Conn 0.7.0 exposes a scoped access snapshot and revoke-by-ID endpoints. HTTP success includes a boolean `revoked`. Revoking the current client is refused by the server, so preserve PHP’s selection and receipt checks. [Conn auth controller](https://github.com/nckrtl/conn/blob/baecc15ef8ade21b72c512fbb93b1c126375c456/apps/server/crates/conn-server/src/http/controllers/auth.rs) · [Access subscription](https://github.com/nckrtl/conn/blob/baecc15ef8ade21b72c512fbb93b1c126375c456/apps/server/crates/conn-server/src/methods/server.rs)

The chart traces the stock PHP/Swamp owner. Keep public admission and caller authorization, run ownership, timeout reconciliation and terminal projection together. A lost provider reply needs its own recovery evidence before another write can be considered.

Conn 0.7.0 is pinned by #4489. ADR 0275 and #4490 put managed-authority notices on JetStream `TARGET_NOTICES` under `orbit-nats`, alongside PHP’s configured Reverb publisher. Conn 0.7.0 still reads `relay_url` and fails closed on revocation consumer loss. Preserve the discovery alias and compatible imports while this release is deployed. The six ordinary Operations use provider APIs and private Swamp results. Managed-grant revocation has its own admission and notice publisher. [Conn 0.7.0 notice client](https://github.com/nckrtl/conn/blob/baecc15ef8ade21b72c512fbb93b1c126375c456/apps/server/crates/conn-server/src/managed/notices.rs)

## Stock proof

Revoke an owned delivered pairing with one matching usable session and an unrelated control client. Expect revoked_sessions=1 and local settlement. With zero revoked sessions, assert conn.revocation_unmatched and preserved local pairing data, including for an undelivered link.

[Persistent PHP feature baseline](../../swamp/conn/pairing_revoke/proof.yaml) runs the selected stock tests against isolated SQLite and fake provider or Swamp boundaries. The live comparison above requires a disposable Conn 0.7.0 target and real nested Swamp execution.

## Source pins

PHP and stock workflow pins use `origin/main` at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The landed Conn and executor contract pins use `f9f06d2cb1`, the parent migration’s upstream snapshot.

- `e4820cb0926979d10b26a1f88dae8e48a873ce48` `apps/gateway/extensions/conn/src/Actions/RevokeConnPairingsAction.php`
- `7340d765d674fddff9aa2d1fa1102728d6abc808` `apps/gateway/extensions/conn/routes/api.php`
- `a059813e9a3164dc0c0ecec5f5e7f3f873a2e3bd` `apps/gateway/extensions/conn/src/Domain/ConnRevocationProjection.php`
- `0797b3572d8d461fe2627deefed54e482456aebb` `apps/gateway/extensions/conn/src/Domain/ConnDirectOperations.php`
- `23da9ffe037cc991cd5b08a60362e92337bac07b` `swamp/workflows/workflow-operation-conn-pairing-revoke.yaml`
- `8abcb1958308e3707da18810f86e313a90fac837` `apps/gateway/extensions/conn/src/Domain/Managed/NatsConnManagedNoticePublisher.php`
- `95a15517c71a16cd9d200c4104c33656e5ab637b` `apps/agent/crates/executor-core/src/action.rs`
