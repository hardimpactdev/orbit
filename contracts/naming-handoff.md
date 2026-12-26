# Naming handoff

What the naming audit ([README](README.md#retired-names)) cannot finish by itself: the fallbacks that still read a former name, the internal names on its debt list, and the documents that live outside this repository.

## Remove the transition fallbacks

Each fallback stays until its precondition is shown to hold on the live fleet. Nothing in this repository can show that. Remove one row at a time, with its tests, its chart and its docs, then run `python3 contracts/check_naming_audit.py --shrink`.

| Fallback | Where | Remove it when |
| --- | --- | --- |
| `orbit-nats-user:gateway` | `crates/hub-core/src/nats_auth.rs`, `crates/hub-core/src/db/nats_user.rs` | `orbit-hub hub-rename confirm` has succeeded on every Hub, nested fleets and their seeds included, so each stored phase is `Retired`. A Hub in an earlier phase connects as this user: without it, the Hub loses its broker. |
| The `station` and `station_observation` copies of `NodeState`, and the `station` member of `node.converge` | `crates/proto/src/state.rs`, `crates/agent/src/executor/converge.rs`, `crates/hub-core/src/operations/former_names.rs` | Every Agent announces the capability `names.present`, offline Macs and VM templates included, and no Hub can roll back to a release that reads only the former names. |
| `gateway.orbit` in the private zone | `crates/hub-core/src/vpn_zone.rs` (`LEGACY_HUB_NAME`) | No client asks for it. This tree still does: the pull request panel (`conn/apps/gpui/panels/pull-request/src/bridge.ts`), the nodes relay panel and the TypeScript bridge (`contracts/typescript/export.mjs`) use it, because installed Conn apps relay Hub requests to that name alone. Raise the oldest supported Conn app first, then move those three. |
| `gateway.<suffix>` in `HubHosts` | `crates/hub-core/src/access.rs` | The row above is done, and no proxy, GitHub App callback or bookmark uses the name. |
| The Hub's role recorded as `gateway` | `crates/proto/src/lib.rs` (`LEGACY_HUB_ROLE`) | No node of any fleet records the role under that name. |

Stays for good: parsing saved `https://gateway.orbit/…/documents/…` links (`conn/crates/conn-orbit/src/documents.rs`), the reserved DNS label `gateway`, the notice in `conn/LICENSE` and the recorded sessions.

Waits for the iPhone app's own cutover: the bundle ID `com.nckrtl.conn.ios`, the display name `Commander` and its permission texts. `conn/apps/ios/scripts/ios_release.py` refuses a build with another name, so the app, its tests and that script change together.

## Work off the debt list

`naming-audit-debt.json` holds internal identifiers, file names, comments and log texts. Rename one crate or folder per change, so a review can tell a rename from a change in behavior. Before renaming a string, check that it is not stored, sent or matched by an installed release.

## Update the documents outside this repository

- [ ] Orbit Project Docs: `AGENTS.md`, `routing.md` and document 221 say Hub, Orbit Agent, Conn Server, Conn for Mac, Conn for iPhone and Remote Control.
- [ ] Agent nodes: `AGENTS.md` and the installed skills name `orbit-hub`, `orbit-agent`, `conn-server` and `https://hub.orbit`.
- [ ] `orbit-panel`: its docs use `/api/v1/hub/*` and `hub.*` error codes. Its requests keep `gateway.orbit` until the third row above is done.
- [ ] Recall: replace saved entries that teach a former name, and keep one that maps former names to current ones.
- [ ] Search each of them for `gateway`, `Station`, `Factory`, `Commander`, `Technician` and `T3`, and keep only text about history or a network gateway.
