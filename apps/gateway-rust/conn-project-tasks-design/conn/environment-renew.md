# conn.environment_renew

[Chart](environment-renew.mmd) · R1 · blob `04d2a7aca7b9f14c1548f062c0fe714479655d4d`

## Approved chart scope

Public container renewal, due sweep and wake, with the recorded T3/Conn Server program and private vault result. Host servers renew themselves.

The signed `conn.guest_session.issue` primitive checks the admitted guest, environment ID, account and regular server binary. It seals the token and expiry to the Gateway. The receipt plan keeps the original step identity through journal recovery, and uses the same server-side session subject for any further admission of that credential revision.

Conn 0.7.0 supports `auth session issue` with `--label`, `--ttl` and `--json`. Stock passes the Gateway label and a 3650-day TTL for Conn Server. The JSON is secret-bearing. [Conn CLI](https://github.com/nckrtl/conn/blob/baecc15ef8ade21b72c512fbb93b1c126375c456/apps/server/crates/conn-server/src/cli.rs)

The chart traces the stock PHP/Swamp owner. Keep public admission and caller authorization, run ownership, timeout reconciliation and terminal projection together. A lost provider reply needs its own recovery evidence before another write can be considered.

Conn 0.7.0 is pinned by #4489. ADR 0275 and #4490 put managed-authority notices on JetStream `TARGET_NOTICES` under `orbit-nats`, alongside PHP’s configured Reverb publisher. Conn 0.7.0 still reads `relay_url` and fails closed on revocation consumer loss. Preserve the discovery alias and compatible imports while this release is deployed. The six ordinary Operations use provider APIs and private Swamp results. Managed-grant revocation has its own admission and notice publisher. [Conn 0.7.0 notice client](https://github.com/nckrtl/conn/blob/baecc15ef8ade21b72c512fbb93b1c126375c456/apps/server/crates/conn-server/src/managed/notices.rs)

## Stock proof

Use a registered running Conn Server container, verify exactly one local issue, new usable credential and expiry, revision increment and eligible follow-up. Verify refusal preserves the old credential.

[Persistent PHP feature baseline](../../swamp/conn/environment_renew/proof.yaml) runs the selected stock tests against isolated SQLite and fake provider or Swamp boundaries. The live comparison above requires a disposable Conn 0.7.0 target and real nested Swamp execution.

The [guest pair](../../swamp/conn/environment_renew/guest-pair.yaml) exercises the stock CLI and signed executor on separate disposable Conn 0.7.0 guests. Run `swamp/conn/environment_renew/run-guest-pair EXECUTOR CONN_TARBALL` from the spike checkout. It drives the isolated guests from Swamp on the nested Gateway and checks that the signed replay returned the first session, the replacements authenticate, and older sessions and fixtures were removed. The ordinary Gateway admission, JetStream delivery, receipt projection and cleanup need a combined fleet proof.

## Source pins

PHP and stock workflow pins use `origin/main` at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The landed Conn and executor contract pins use `f9f06d2cb1`, the parent migration’s upstream snapshot.

- `cd3a0ef66b450b3a2c44e72cea01cfd016cde772` `apps/gateway/extensions/conn/src/Actions/AdmitConnRenewalAction.php`
- `7340d765d674fddff9aa2d1fa1102728d6abc808` `apps/gateway/extensions/conn/routes/api.php`
- `ab4eaba4e17ebe9cb0ffcdf62a14722a183f4cf3` `apps/gateway/extensions/conn/src/Domain/ConnRenewalProjection.php`
- `0797b3572d8d461fe2627deefed54e482456aebb` `apps/gateway/extensions/conn/src/Domain/ConnDirectOperations.php`
- `1549767c202e1a87e083639feaf72ab62b04b094` `swamp/workflows/workflow-operation-conn-environment-renew.yaml`
- `8abcb1958308e3707da18810f86e313a90fac837` `apps/gateway/extensions/conn/src/Domain/Managed/NatsConnManagedNoticePublisher.php`
- `95a15517c71a16cd9d200c4104c33656e5ab637b` `apps/agent/crates/executor-core/src/action.rs`
