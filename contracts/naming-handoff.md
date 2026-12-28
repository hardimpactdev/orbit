# Naming handoff

What the naming audit ([README](README.md#retired-names)) cannot finish by itself: the fallbacks that still read a former name, and the documents that live outside this repository.

## Remove the transition fallbacks

Each fallback stays until its precondition is shown to hold on the live fleet. Nothing in this repository can show that. Remove one row at a time, with its tests, its chart and its docs, then run `python3 contracts/check_naming_audit.py --shrink`.

| Fallback | Where | Remove it when |
| --- | --- | --- |
| `orbit-nats-user:gateway` | `crates/hub-core/src/nats_auth.rs`, `crates/hub-core/src/db/nats_user.rs` | `orbit-hub hub-rename confirm` has succeeded on every Hub, nested fleets and their seeds included, so each stored phase is `Retired`. A Hub in an earlier phase connects as this user: without it, the Hub loses its broker. |
| `gateway.orbit` in the private zone | `crates/hub-core/src/vpn_zone.rs` (`LEGACY_HUB_NAME`) | No client asks for it. This tree's panels and TypeScript bridge ask for `hub.orbit`, so they need a Conn app that relays to it. An older installed app and `orbit-panel` still ask for the former name. Conn sends nothing there, but its panel guard checks requests to it (`FORMER_HUB_HOST` in `conn/crates/conn-orbit/src/panels/bridge_guard.rs`); that check goes with this row. |
| `gateway.<suffix>` in `HubHosts` | `crates/hub-core/src/access.rs` | The row above is done, and no proxy, GitHub App callback or bookmark uses the name. |
| The Hub's role recorded as `gateway` | `crates/proto/src/lib.rs` (`LEGACY_HUB_ROLE`) | No node of any fleet records the role under that name. |
| The `gateway` member of a private site's authorization | `crates/proto/src/ingress.rs` (`Authorization`) | No node's `agent/caddy.json` holds it. An Agent writes that file again only when a site changes, and refuses every Caddy change while it cannot read it. |
| The `gateway` member of the broker's authorization | `crates/proto/src/nats.rs` (`Authorization::former`) | The first row is done. The member carries the former user during a rotation, and Agents of every release read it under this name. |
| The receipts consumer `gateway-receipts` a launching Hub leaves | `crates/hub-core/src/bus.rs` (`LAUNCHER_RECEIPTS`) | Every Hub runs a release that has `LAUNCHER_RECEIPTS`, so no launching Hub makes that consumer any more. |
| The diagram icon `gateway`, drawn as `hub` | `tools/sequence-diagram/src/icons.ts` (`FORMER_ICONS`) | `docs/flows/hub/hub-rename.mmd` is gone and no saved chart selects `icon=gateway`. |
| Built-in targets a release pipelines file names as before | `crates/hub-core/src/release_pipelines.rs` (`parse_managed_file`) | No start of any Hub logs that its `ORBIT_RELEASE_PIPELINES_CONFIG` file names a built-in target by a former name. The API refuses those names already. |
| The refusal of an `app-install.toml` or `apple-signing.toml` entry under a former built-in ID | `crates/agent/src/macos/policy_config.rs` (`refuse_former_id`) | No Mac's file has one. Until its operator renames the entry, that Mac installs or signs nothing: an ignored entry would lift the restrictions it sets. |
| The former path of a Conn Server's environment document and the former name of its protocol header | `crates/agent/src/conn_guest.rs` (`FORMER_ENVIRONMENT_PATH`, `ORCHESTRATION_PROTOCOL`) | No Instance or host runs a Conn Server from before the rename, sleeping Instances included. Such a server answers only to these, so without them it never proves idle and never restarts onto the node's release. |

Stays for good: the reserved DNS label `gateway`, the iPhone app's bundle ID `com.nckrtl.conn.ios` (a new one would install a second app and leave the first one's state behind), the notice in `conn/LICENSE` and the recorded sessions.

## Update the documents outside this repository

- [ ] Orbit Project Docs: `AGENTS.md`, `routing.md` and document 221 say Hub, Orbit Agent, Conn Server, Conn for Mac, Conn for iPhone and Remote Control.
- [ ] Agent nodes: `AGENTS.md` and the installed skills name `orbit-hub`, `orbit-agent`, `conn-server` and `https://hub.orbit`.
- [ ] `orbit-panel`: its docs use `/api/v1/hub/*` and `hub.*` error codes. Its requests keep `gateway.orbit` until the second row above is done.
- [ ] Recall: replace saved entries that teach a former name, and keep one that maps former names to current ones.
- [ ] Search each of them for `gateway`, `Station`, `Factory`, `Commander`, `Technician` and `T3`, and keep only text about history or a network gateway.
