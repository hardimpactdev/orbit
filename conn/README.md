# Conn

Conn runs coding-agent threads on a Rust server. The Mac and iPhone apps connect to the same server to start a thread, follow its work, and answer agent requests.

| App | Implementation | Build and run |
| --- | --- | --- |
| Desktop | Rust and GPUI on macOS, with an embedded browser and Orbit-hosted web panels | [Desktop guide](apps/gpui/README.md) |
| iOS | SwiftUI with Swift bindings to the shared Rust client | [iPhone guide](apps/ios/README.md) |
| Server | Rust, with adapters for Codex, Claude, Grok and Antigravity | [Server guide](apps/server/README.md) |

The two clients share the [Rust crates](crates/). The server owns the [wire protocol and contract](apps/server/crates/conn-contract/). The Conn core, desktop, and server have separate Cargo workspaces so Linux server builds stay independent of macOS dependencies.

## Development

Start each command below in `conn/` inside the feature checkout. For Apple builds use the [Conn build environment](AGENTS.md#build-and-verification). For both products, see the [repository documentation index](../README.md#documentation).

The Conn `t3.json` supplies the project actions that installed Conn clients can import. Those actions run the shared-core tests and server checks.

- Run `cargo test --locked --workspace` in `conn/` for the shared core.
- Run `(cd apps/server && tools/check.sh)` for the server and `(cd apps/gpui && scripts/check.sh)` in the Apple guest for the desktop. The iPhone guide covers bindings, the simulator, and the Xcode tests.
- From `conn/` (`cd conn` at the monorepo root), run `npm ci --prefix tools/design-labs`, then open the [desktop lab](tools/design-labs/lab-gpui/) with `npm --prefix tools/design-labs run lab:gpui` or the [iPhone lab](tools/design-labs/lab-ios/) with `npm --prefix tools/design-labs run lab:ios`. Both labs use local fixtures.
- The Mac app ships no web panels. Orbit hosts the [panel sources](apps/gpui/panels/), and each has its own Bun checks. Use the [panel starter](tools/panel-starter/README.md) to create a panel.
- Architecture, concepts, and interactive sequence diagrams live in the [Mintlify docs](docs/README.md) (`python3 docs/flows/build.py` rebuilds diagram data, `cd docs && npx mint dev` previews locally).

For provider maintenance, the [AI CLI provider guide](../.agents/skills/audit-ai-cli-providers/SKILL.md) explains how to check new vendor releases of Codex, Claude Code, the Claude Agent SDK, Grok and Antigravity and prove them against Conn Server's drivers. Comparing with upstream T3 Code is an optional reference check, and only that check needs an upstream checkout.

Conn originated in T3 Code. The [MIT license](LICENSE) includes the original copyright notice.
