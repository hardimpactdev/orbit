# conn.environment_restart

[Chart](environment-restart.mmd) · R1 · blob `b2eeb12f1c50c2a866301365c7cf26a98b95ffff`

## Approved chart scope

Instance and Node restart admissions plus guest guard, readiness and PHP projection. Preserve the active-Instance lock and stock decision vocabulary.

Landed systemd.unit.read/restart and cgroup.busy.read are Node-scoped. Need a typed guest file read and guest-scoped unit/member guard with a journaled restart. Separate unfenced reads do not give that guard.

Conn 0.7.0 serves a public environment descriptor at `/.well-known/t3/environment`. Keep the admitted label comparison and readiness deadline in the Gateway and preserve the guest guard. [Conn HTTP routes](https://github.com/nckrtl/conn/blob/baecc15ef8ade21b72c512fbb93b1c126375c456/apps/server/crates/conn-server/src/http/controllers/mod.rs)

The chart traces the stock PHP/Swamp owner. Keep public admission and caller authorization, run ownership, timeout reconciliation and terminal projection together. A lost provider reply needs its own recovery evidence before another write can be considered.

Conn 0.7.0 is pinned by #4489. ADR 0275 and #4490 put managed-authority notices on JetStream `TARGET_NOTICES` under `orbit-nats`, alongside PHP’s configured Reverb publisher. Conn 0.7.0 still reads `relay_url` and fails closed on revocation consumer loss. Preserve the discovery alias and compatible imports while this release is deployed. The six ordinary Operations use provider APIs and private Swamp results. Managed-grant revocation has its own admission and notice publisher. [Conn 0.7.0 notice client](https://github.com/nckrtl/conn/blob/baecc15ef8ade21b72c512fbb93b1c126375c456/apps/server/crates/conn-server/src/managed/notices.rs)

## Stock proof

Use an idle disposable running guest with stale label and the desired name already written. Verify one restart and label convergence, then current. Test no restart for busy work.

[Persistent PHP feature baseline](../../swamp/conn/environment_restart/proof.yaml) runs the selected stock tests against isolated SQLite and fake provider or Swamp boundaries. The live comparison above requires a disposable Conn 0.7.0 target and real nested Swamp execution.

## Source pins

PHP and stock workflow pins use `origin/main` at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The landed Conn and executor contract pins use `f9f06d2cb1`, the parent migration’s upstream snapshot.

- `e20a51846cf21956e736bad5225f3295f9d4bb31` `apps/gateway/extensions/conn/src/Actions/AdmitConnEnvironmentRestartAction.php`
- `7340d765d674fddff9aa2d1fa1102728d6abc808` `apps/gateway/extensions/conn/routes/api.php`
- `99b038830bd368b011667bd758dd41a08eb55cfe` `apps/gateway/extensions/conn/src/Domain/ConnEnvironmentRestartProjection.php`
- `0797b3572d8d461fe2627deefed54e482456aebb` `apps/gateway/extensions/conn/src/Domain/ConnDirectOperations.php`
- `e3b4d4eb1840a2403d0c3f254ff4b46b24cdb44f` `swamp/workflows/workflow-operation-conn-environment-restart.yaml`
- `8abcb1958308e3707da18810f86e313a90fac837` `apps/gateway/extensions/conn/src/Domain/Managed/NatsConnManagedNoticePublisher.php`
- `95a15517c71a16cd9d200c4104c33656e5ab637b` `apps/agent/crates/executor-core/src/action.rs`
- `06e25cd0b9b65c4b020d30a0e9bfc47aec7929ac` `swamp/ansible/conn-environment-restart.yml`
