# conn.session_hold

[Chart](session-hold.mmd) · R1 · blob `75ec48d1186da3e6c5100919705024b57432963f`

## Approved chart scope

Caller-bound GET miss and hit, open hold deduplication, sweeper renewal and withdrawal/owed revoke, including races with explicit revoke.

No signed host action. Verify provider correlation for both issue and one-time exchange after a lost reply, with private custody of intermediate and final credentials.

Conn 0.7.0 atomically spends the pairing code and stores the session under a hash of the issued bearer. Repeating the exchange cannot recover that bearer. [Conn auth controller](https://github.com/nckrtl/conn/blob/baecc15ef8ade21b72c512fbb93b1c126375c456/apps/server/crates/conn-server/src/http/controllers/auth.rs) · [Conn auth store](https://github.com/nckrtl/conn/blob/baecc15ef8ade21b72c512fbb93b1c126375c456/apps/server/crates/conn-server/src/auth.rs)

The chart traces the stock PHP/Swamp owner. Keep public admission and caller authorization, run ownership, timeout reconciliation and terminal projection together. A lost provider reply needs its own recovery evidence before another write can be considered.

Conn 0.7.0 is pinned by #4489. ADR 0275 and #4490 put managed-authority notices on JetStream `TARGET_NOTICES` under `orbit-nats`, alongside PHP’s configured Reverb publisher. Conn 0.7.0 still reads `relay_url` and fails closed on revocation consumer loss. Preserve the discovery alias and compatible imports while this release is deployed. The six ordinary Operations use provider APIs and private Swamp results. Managed-grant revocation has its own admission and notice publisher. [Conn 0.7.0 notice client](https://github.com/nckrtl/conn/blob/baecc15ef8ade21b72c512fbb93b1c126375c456/apps/server/crates/conn-server/src/managed/notices.rs)

## Stock proof

GET twice before settlement and observe the same Operation, one issue and redemption, then 200 no-store for the same caller with a usable held session. Check isolation from another caller.

[Persistent PHP feature baseline](../../swamp/conn/session_hold/proof.yaml) runs the selected stock tests against isolated SQLite and fake provider or Swamp boundaries. The live comparison above requires a disposable Conn 0.7.0 target and real nested Swamp execution.

## Source pins

PHP and stock workflow pins use `origin/main` at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The landed Conn and executor contract pins use `f9f06d2cb1`, the parent migration’s upstream snapshot.

- `cfb481c932f12543214ffd557b6079219bf5bc10` `apps/gateway/extensions/conn/src/Actions/AdmitConnSessionHoldAction.php`
- `7340d765d674fddff9aa2d1fa1102728d6abc808` `apps/gateway/extensions/conn/routes/api.php`
- `7b46006e8bbc4235579bcc658ae0ca82a1464f99` `apps/gateway/extensions/conn/src/Domain/ConnSessionHoldProjection.php`
- `0797b3572d8d461fe2627deefed54e482456aebb` `apps/gateway/extensions/conn/src/Domain/ConnDirectOperations.php`
- `b9b928809a5c2f3b48d1e9df2ad04d6414db5f3e` `swamp/workflows/workflow-operation-conn-session-hold.yaml`
- `8abcb1958308e3707da18810f86e313a90fac837` `apps/gateway/extensions/conn/src/Domain/Managed/NatsConnManagedNoticePublisher.php`
- `95a15517c71a16cd9d200c4104c33656e5ab637b` `apps/agent/crates/executor-core/src/action.rs`
