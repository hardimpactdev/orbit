# Orbit and Conn

One repository, two products that build, release, and deploy separately. **Orbit** manages a fleet of machines, the development and production instances on them, and the tasks that run there. **Conn** runs coding-agent threads on Conn Server with native Mac and iPhone clients.

## Documentation

| I want to… | Orbit | Conn |
| --- | --- | --- |
| Get started | [Use Orbit](docs/index.mdx) · [Create a Project and Instance](docs/guides/first-project-and-instance.mdx) | [Use Conn](conn/docs/index.mdx) · [Connect a client](conn/apps/server/README.md#pair-a-client) |
| Understand the architecture | [Hub, agents and Nodes](docs/architecture.mdx) · [Architectural Charter](docs/design/architecture-charter.md) | [Server, shared core and clients](conn/docs/architecture.mdx) |
| Integrate a client | [Hub HTTP API](docs/api/overview.mdx) · [MCP tools](docs/api/mcp/tools.mdx) · [Live events](docs/concepts/live-events.mdx) | [Server wire protocol](conn/docs/reference/wire-protocol.mdx) · [MCP tools](conn/docs/reference/mcp-tools.mdx) |
| Follow work across products | [Follow an Operation](docs/guides/follow-an-operation.mdx) · [Get an Instance session](docs/api/conn/environment-session.mdx) | [Start a thread on an Orbit Project](conn/docs/flows/orbit-project-thread.mdx) |
| Deploy or recover | [Fleet releases](docs/concepts/fleet-releases.mdx) · [Roll back an Instance](docs/api/instance/rollback.mdx) | [Server releases](conn/apps/server/README.md#upkeep) · [Recover thread state](conn/docs/concepts/threads-and-engine.mdx) |

For contributor checks and release ownership, see [verifying a cross-product change](monorepo/README.md). Source and release assets live in [hardimpactdev/orbit](https://github.com/hardimpactdev/orbit).

## Repository layout

```text
crates/hub*            Hub control plane (orbit-hub): HTTP API (/api/v1), MCP (/mcp), SQLite WAL, auth, convergence
crates/hub-core/       Core Hub state, access rules, the Hub's end of the message bus, and SQLite migrations (database/migrations/)
crates/ext-*           Optional Hub extensions (tasks, conn, ai-router, analytics, documents, factory, metrics, vault, …)
crates/agent*          Orbit Agent (orbit-agent): Linux and macOS observer/executor binary
crates/proto           Shared Hub ↔ Agent message types
crates/{incus,host,git,docker,firewall,proxy,power,redact}
                       Focused executor libraries called by orbit-agent
crates/orbit-bus       The fleet's message bus server; its wire format and client are contracts/bus-proto and contracts/bus-client
contracts/             Shared OpenAPI exporter, wire definitions, fixtures, and TypeScript bridge
conn/                  Conn Server (conn/apps/server), shared Rust core (conn/crates), Mac (conn/apps/gpui), iPhone (conn/apps/ios)
apps/remote-control    Remote Control desktop/screen service
docs/                  Orbit Mintlify docs site and operation flow charts (docs/flows/<family>/<command>.mmd)
proofs/                Live proofs of the operations on disposable Incus worlds (Bun)
tools/ci-plan/         Shared CI and local check planner (monorepo/check.py)
```

## How Orbit changes work

1. **Contract first:** Draw or update the operation's Mermaid flow chart in `docs/flows/<family>/<command>.mmd` and regenerate flow data with `python3 docs/flows/build.py`.
2. **Implement:** Build what the chart specifies while keeping the invariants in [docs/design/architecture-charter.md](docs/design/architecture-charter.md). Callers use the HTTP API or MCP; Orbit has no CLI.
3. **Prove:** Add or update the operation's Rust tests, and its live proof in [proofs/](proofs/README.md) when it changes a real machine.

## Local build & runtime notes

- **Build:** `cargo build` (on Linux build hosts, use `dev/cargo.sh` for shared build slots and caches). Each `conn/` workspace (`conn/`, `conn/apps/server/`, `conn/apps/gpui/`) keeps its own lockfile and `rust-toolchain.toml`.
- **Hub state & secrets:** The Hub stores state in SQLite (`ORBIT_DB`, WAL mode) with migrations under `crates/hub-core/database/migrations` and encrypts secrets at rest using `APP_KEY` (`APP_PREVIOUS_KEYS` for rotation).
- **Liveness & transport:** Managed nodes connect to `orbit-bus`, Orbit's own message bus, with a certificate for their own key and take only orders the Hub signed. The bus says who is online, with a 10-second disconnect grace window, and keeps nothing on disk; node state lives in the Hub's memory. See [docs/architecture.mdx](docs/architecture.mdx) for the full transport, firewall, and runtime reference.
