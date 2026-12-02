# Conn provider attempts and terminal receipts

The private Conn endpoints use the existing Operation row as the effect journal. The Gateway must commit the selected owner, run ID and administrator credential snapshot with the admitted Operation before dispatch. Store the run as `state.swamp_run_id`, set `state.engine.owner` to `rust` and store the admission-time credential in `state.engine.conn_admin_snapshot` using Laravel's string encryption with the Gateway application key. Public requests cannot supply any of these fields.

The Unix handler checks the Operation kind, target, run, registration URL and credential snapshot before claiming work. It also checks the pairing owner, admitted issue body, revoke selectors or cleanup revision as appropriate. The journal stores an encrypted request fingerprint. A second request with the same attempt identity returns the encrypted receipt after it is available. The provider call survives a disconnected Unix client. An elapsed attempt whose worker lost the reply settles to the operation-specific failure without issuing the request again. Conn 0.7.0 cannot replay a minted credential.

| Operation | Effect claims | Terminal receipt |
| --- | --- | --- |
| `conn.pairing_create` | Issue the admitted link once. | Issued-link metadata and an encrypted, owner-bound credential, or the issue failure. |
| `conn.session_hold` | Issue once, then redeem the exact link stored in that run's issue receipt. | Held-session metadata and an encrypted, owner-bound token, or an issue or redemption failure. |
| `conn.pairing_revoke` | Select against the admitted pairing and link snapshots and revoke. | Session and link receipts retain completed indexes for partial projection. A zero match follows the stock unmatched path. |
| `conn.gateway_sessions_revoke` | Revoke old Gateway sessions for the admitted revision using its administrator snapshot. | Revoked count and admitted revision, or the revocation failure. |

The projector reads `POST /api/v1/private/conn/terminal-attempt` with `operation_id` and `run` after the effect. A hold with an issued link waits for redemption. Use the private receipt with the existing locked Conn projection and publish only the Operation's public result. Call `POST /api/v1/private/conn/retire-attempts` with the same identity after the projector commits. The retirement handler requires a terminal Operation and removes its encrypted snapshot and receipts. Both endpoints require the trusted Unix ingress extension.

## Runtime integration required

In the parent-owned `src/families/conn_tasks/mod.rs`, compile `mod conn` in the serving binary and call `conn::register(routing)` from the Unix family listener's registration. The public route in `a7b1c4cf1e` selects Rust for Conn identity and Operation show/cancel. The four affected actions still use direct PHP execution. The parent integration must choose the owner before stock Swamp dispatch, persist the exact registration and run snapshot, drive or recover the private effect, and import the receipt into the stock projector. The projector must keep the original run fence and preserve admission, caller binding, completion hooks and owed work. Keep admitted Rust Operations draining through their original worker during route rollback.

The paired workflow covers stock PHP feature fixtures and Rust provider and attempt contracts. It does not configure candidate public mutation routing or import the private receipt into a running Gateway's Operation projector.
