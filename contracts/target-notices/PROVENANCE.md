# Provenance

`orbit-target-notices` holds the part of `orbit-nats` that Conn's production code uses. The rest stays behind.

- Source: `hardimpactdev/orbit-php` at `47c0ccc0be4969cc8be485233dc0933660fa0cec`, crate `apps/agent/crates/orbit-nats` (MIT, `LICENSE` copied here unchanged, blob `261e1f92`).
- Files used (git blob IDs at that revision):
  - `src/ids.rs` `b2d82809`: `EnvironmentId` and its rule (1 to 255 characters, no ASCII whitespace).
  - `src/events.rs` `aaee4090`: `AuthorityRevokedNotice`.
  - `src/subjects.rs` `ad65a632`: `TARGET_NOTICES`, `TARGET_NOTICES_FILTER`, `target_revoked`.
  - `src/client.rs` `c5a38d85`: the consumer name, the reply inbox, the open and pull subjects and payloads, the 5 s timeout, `Reply` (here `PullReply`), the open confirmation and the fenced decode of `RevocationSubscription`.
- Grant and publisher, for the fixtures: `apps/gateway/app/Domain/Engine/NodeBusAccess.php` `84488447`, `apps/gateway/app/Infrastructure/Engine/EngineBus.php` `c6b63db7`, `apps/gateway/tests/Feature/Extensions/Conn/ConnManagedRevocationTest.php` `f97a9875`.

## What changed

- The crate holds only the wire. The pull loop is conn-server's (`conn/apps/server/crates/conn-server/src/managed/revocations.rs`), with the fail-closed path (`OnLoss::Fail`) and nothing else. The reprovisioning path that `EVENTS` used was never used for target notices, so it was not carried over.
- `ParseIdError` became `InvalidEnvironmentId`, because only the environment rule is left. `thiserror` is gone.
- Not carried over: `NodeId`, `TargetId`, `OperationId`, `ProfileEventKey`, `Nonce`, `RecordEventType`, `EventEnvelope`, `SequencedEvent`, `ConnInvalidation`, `ProfileUpdatedNotice`, the machine and seal modules, `crypto`, and the `EVENTS` and `PROFILE_NOTICES` clients. Conn's production code used none of them.

## Compared with current Orbit

The Rust Gateway in this repository (`crates/`) serves no `TARGET_NOTICES` stream, no `conn-target:` NATS user and no `nats.open.*` import yet. Its record events use the same `{type, id, at, data}` envelope on `<prefix>.events.<type>` (`crates/gateway-core/src/realtime.rs`), and Conn decodes those with its own `RecordNotice`. So this wire is the legacy Gateway's, kept as it was, and `tests/fixtures/orbit-php-47c0ccc0.json` holds that exchange. When Orbit serves managed target notices, its charted contract takes over, and the fixtures show what must stay compatible.
