# conn-server

Paths and commands here start in `conn/apps/server/`. Read `docs/status.md` first: it says what is proven, what is not, and what is left, in order.
Update it with every merged step.

Conn Server serves the desktop and iOS clients. Each Orbit container runs its own Rust server.

Read `README.md` before you change code. It gives the crates, the three interfaces (Provider,
Engine, method table) and the wire protocol. Each crate has its own `README.md`.

## Rules

1. **Own implementation.** Design in Rust around the client contract, `/mcp` and the
   provider protocols.
2. **Memory first.** One tokio thread, no worker pools. Blocking work runs on
   `spawn_blocking`, never on the runtime thread; `std::fs`, `std::process`, SQLite, `flock`
   and `fsync` count. No cache, buffer, map or queue that grows without bound. Measure before
   and after a change that holds state.
3. **Use official provider interfaces.** Check launch and protocol changes against the
   vendor's CLI or SDK. See [Providers](#providers).
4. **Maintained crates.** Prefer a popular, actively maintained crate over our own code when
   its measured cost in binary size and memory is small and it fits the one-thread runtime.
   Check a crate's state on crates.io, not from memory. State each new dependency and why.
5. **A panic stops the server** (`panic = "abort"`). No `unwrap`, `expect`, indexing or
   slicing on a path that outside input can reach: a client, a provider, `git` output, a file,
   a stored row. `unsafe` is forbidden in our code.
6. **Advertise only supported capabilities.** Leave unsupported methods unregistered
   so they answer "not supported".
7. **Edit frozen files by hand.** Conn owns the files in [Frozen files](README.md#frozen-files).
   Follow the [catalog procedure](docs/upkeep.md#model-catalogs) for models.
8. **Commit locally.** Push or open a pull request only when Nick asks.

## Providers

Check the executable, arguments, environment, identity markers, handshake, requests,
prompt text and shutdown against the supported vendor interface.

| Provider | Official interface | Here |
| --- | --- | --- |
| Claude | Anthropic's Claude Agent SDK (`@anthropic-ai/claude-agent-sdk`) | `crates/conn-provider-claude` and the SDK host (`helpers/sdk-host`), a small Node program that the Rust server starts with the first session and stops after the last |
| Codex | `codex app-server`, JSON-RPC over stdio | `crates/conn-provider-codex` |
| Cursor, OpenCode, Muse | The vendor's SDK | Not built. They go in the same Node helper. |
| Grok, Kiro, fx, Antigravity, ACP registry | ACP (Agent Client Protocol) over stdio | `crates/conn-provider-acp` offers Grok and Antigravity (`agy`) when enabled in settings. See the crate README for coverage. |
| Pi | | Out of scope. |

- Never write a vendor SDK's private protocol by hand, and never set an SDK's identity markers
  by hand.
- Never read, store or pass on a provider's credentials, and never call a provider's API from
  the server. Only the official binary or SDK does that.
- Follow vendor release notes for CLI and SDK changes.
- The Node helper is the SDK host, `helpers/sdk-host` (protocol in its `PROTOCOL.md`). It runs
  every vendor SDK; a new SDK provider is one more driver module there, not a second helper.

## Safety

- **Never touch a real T3 home.** The `conn-server` binary's default base folder is `~/.t3`,
  like `t3`. Every test, script and manual run passes `--state-dir <a temp folder>`.
- Never change Claude, Codex or other provider settings or credentials on the machine.
  Keep real provider, `gh` and Git settings out of tests. Use a disposable home, stand-in
  shell and temporary directory. Keep network traffic on loopback and provider and host
  CLIs off the test `PATH`.
- Tools must start processes with `sealedEnv`, `sealedNodeEnv` or `sealedCargoEnv` from
  `tools/sealed-env.mjs`. Use `gitEnv` for Git and `cargoBuildEnv` for Cargo builds.
  Never pass the shell's environment, `HOME` or `SHELL` on, and never use `env -i`
  without `HOME=`.
- **Hand runs are sealed.** `.cargo/config.toml` runs every binary that cargo starts (tests,
  examples, benches, `cargo run`) through `tools/cargo-runner`: a throwaway HOME, the
  allow-list environment of `tools/sealed-env.mjs` (`sealedRunEnv`), a stand-in `SHELL`, a
  `PATH` without provider or host CLIs, no global git configuration, the status probes and the
  manifest fetch off. It needs `node`. In a test binary, `conn_support::spawn_guard` stops the
  run when a provider or host CLI would start from outside the temp folder or the workspace.
  Reserve `CONN_UNSEALED=1` for live tests, the recorder with a live model and manual
  server use with a real login. Never set it in a script. Cargo reads `~/.gitconfig`
  through `HOME`, so use `sealedCargoEnv` or `cargoBuildEnv` from a tool.
- **Model calls.** Never call a live model by default. A live proof uses the cheapest
  model (Claude Haiku), few turns and an explicit flag or `--ignored`.
- **Build and disk hygiene.** Follow the [Conn build rules](../../AGENTS.md#build-safety)
  and [rust-build-hygiene](../../.agents/skills/rust-build-hygiene/SKILL.md).
- Stop every process you start, by PID. Never `killall` or `pkill`.
- Never read or change the working tree of a shared Conn checkout. Work in your own checkout
  or worktree.

## Server inputs

Orbit handles node grants and environment sessions, and authorizes every call. MCP agents can
only list the environments Orbit lists (`conn_environment_links`). The server serves no
`peerLinks.*` method and has no `environment link-orbit` command. An old `peer-links.json`
stays on disk unread and never authorizes a call.
Keep provider instructions and composer context in sync.

- Steer fallback commits use separate admission and execution locks. Shutdown closes admission
  and drains asynchronously; drop joins synchronous commit execution before it returns. Keep
  the commit callback independent of Tokio and provider state; SQLite interrupt alone is not
  a commit fence.
- Generated files: `crates/conn-gateway-api/src/{types,ops}.rs`, from Orbit's
  `docs/openapi.json` and the crate's `operations.txt`. Regenerate them with
  `cargo run --locked --manifest-path crates/conn-gateway-api/Cargo.toml --features gen`.
  Never edit them by hand. Conn owns the contract, the `/mcp` catalog and texts, the
  upstream tables and the instruction texts. See [Frozen files](README.md#frozen-files).
- `docs/upkeep.md` covers catalog updates.
  `docs/scope.md` says what the server serves and what it skips by decision.

## Where things go

| To add | Put it in | Notes |
| --- | --- | --- |
| An RPC method in an existing area | that area's file in `crates/conn-server/src/methods/` | the method table checks the tag, the kind and the scope against the contract at start |
| A new area | a new file there, and one line in `methods/mod.rs` | |
| A feature service (state that methods, `/mcp` tools or the engine host share) | one field in `Deps` (`crates/conn-server/src/methods/mod.rs`) wired in `crates/conn-server/src/serve.rs`, with application models and tables in `<state-dir>/app.sqlite` owned by `laravel-rust` (`crates/conn-server/src/laravel_app.rs`) alongside `engine.sqlite` | `Deps`, the engine host and `/mcp` share the same handle |
| A part that must stop | one line in `stop_in_order` in `crates/conn-server/src/serve.rs` | say why it sits where it does |
| An engine command or event | `crates/conn-engine` (`commands/`, `runner.rs`, `store/`) | |
| An `/mcp` tool | `crates/conn-mcp/src/tools/` and its row in the hand-owned catalog | |
| A provider | a crate that implements `Provider` and `Session` from `crates/conn-provider`; shared parts go in `crates/conn-provider-support` | [Providers](#providers) |
| A settings rule | `crates/conn-server/src/settings.rs` | |
| A capability or `ServerConfig` flag | `capabilities` / `config_flags` in `crates/conn-server/src/environment.rs`; a capability also has its row in `crates/conn-server/tools/capabilities.json` | Give a reason for disabling a registered capability. Enable a capability only if it has registered methods. |
| A source control rule the engine needs too | `crates/conn-source-control-core`: text in, text out | the engine depends on no feature crate |
| A helper two crates need (time, hex, base64, HMAC, atomic file write, ids) | `crates/conn-support`: small shared helpers (`base64`, `sha2`, `uuid`, `getrandom`, etc.), no async, no state | |
| A dependency | the workspace `Cargo.toml` | state why and what it costs |

## Skills

Three skills from [BeautifulRust](https://github.com/morganlinton/BeautifulRust) live in
`.claude/skills` (see `VENDORED.md`):

- `rust-best-practices`: follow it whenever you write or change Rust here.
- `rust-review`: use it for reviews of a crate or a diff.
- `rust-port`: use it when you bring a feature over from the TypeScript server. Its first two
  steps are our method too: list the observable behaviour, then port or record the tests
  before the code.

`rust-build-hygiene` (the repo's own skill, linked into `.claude/skills`) covers target
folders, profiles, cleanup and the build cap.

Where this project differs from the skills:

- This is an application, not a library. The library-only rules (`missing_docs`,
  `# Errors` sections, `#[non_exhaustive]`) apply to crate boundaries only where they help
  a reader.
- Dependencies cost binary size and memory here, so rule 4 above decides, with numbers.
- `crates/conn-contract/src/generated.rs` is hand-owned and large. Edit it with its existing
  macros, and add a `methods.json` row and a `sampled.jsonl` sample for a new method.

`lints/beautiful-rust/` holds the skills' clippy set. The workspace turns on part of it in
`Cargo.toml` and `clippy.toml`; `CRATES.md` ("Lint set") says which, why, and what follows in
which stage.

## Writing

Write documents, comments, commit messages and reports in clear, brief English: common words,
short sentences, active voice, one idea per sentence. Lead with the answer. Say plainly what is
proven and what is not.
