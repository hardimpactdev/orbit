# conn.pairing_create

[Chart](pairing-create.mmd) · R1 · blob `6efcd75455b9e0fecd709eba9cf5089daeb94dd0`

## Approved chart scope

A caller-owned pairing on a registered server and its optional renewal. Explicit pairing remains available after revocation. Include admission, one-time reveal, owner-bound projection and answered versus unknown failures.

No signed host action. Verify a Conn issuance correlation/replay contract for a lost reply and private vault ownership before a Rust candidate can claim recovery.

Conn 0.7.0 accepts the fixed scopes and `sessionTtl=until-revoked`. Its pairing POST mints a new code and has no request correlation or credential replay. [Conn auth controller](https://github.com/nckrtl/conn/blob/baecc15ef8ade21b72c512fbb93b1c126375c456/apps/server/crates/conn-server/src/http/controllers/auth.rs)

The chart traces the stock PHP/Swamp owner. Keep public admission and caller authorization, run ownership, timeout reconciliation and terminal projection together. A lost provider reply needs its own recovery evidence before another write can be considered.

Conn 0.7.0 is pinned by #4489. ADR 0275 and #4490 put managed-authority notices on JetStream `TARGET_NOTICES` under `orbit-nats`, alongside PHP’s configured Reverb publisher. Conn 0.7.0 still reads `relay_url` and fails closed on revocation consumer loss. Preserve the discovery alias and compatible imports while this release is deployed. The six ordinary Operations use provider APIs and private Swamp results. Managed-grant revocation has its own admission and notice publisher. [Conn 0.7.0 notice client](https://github.com/nckrtl/conn/blob/baecc15ef8ade21b72c512fbb93b1c126375c456/apps/server/crates/conn-server/src/managed/notices.rs)

## Stock proof

One normal create, one provider issue, public Operation metadata, one caller reveal with no-store, then 409 and no disclosure to a different caller.

[Persistent PHP feature baseline](../../swamp/conn/pairing_create/proof.yaml) runs the selected stock tests against isolated SQLite and fake provider or Swamp boundaries. The live comparison above requires a disposable Conn 0.7.0 target and real nested Swamp execution.

## Source pins

PHP and stock workflow pins use `origin/main` at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The landed Conn and executor contract pins use `f9f06d2cb1`, the parent migration’s upstream snapshot.

- `d3a671a38e031e20dcac7818b0dad91b06c5f010` `apps/gateway/extensions/conn/src/Actions/IssueConnPairingAction.php`
- `7340d765d674fddff9aa2d1fa1102728d6abc808` `apps/gateway/extensions/conn/routes/api.php`
- `890234b63fbe77ca82937b063a2a0a00ce3b2f53` `apps/gateway/extensions/conn/src/Domain/ConnPairingProjection.php`
- `0797b3572d8d461fe2627deefed54e482456aebb` `apps/gateway/extensions/conn/src/Domain/ConnDirectOperations.php`
- `ecae12c7b92ccb9ecd392f18acf6588a146e9c46` `swamp/workflows/workflow-operation-conn-pairing-create.yaml`
- `8abcb1958308e3707da18810f86e313a90fac837` `apps/gateway/extensions/conn/src/Domain/Managed/NatsConnManagedNoticePublisher.php`
- `95a15517c71a16cd9d200c4104c33656e5ab637b` `apps/agent/crates/executor-core/src/action.rs`
