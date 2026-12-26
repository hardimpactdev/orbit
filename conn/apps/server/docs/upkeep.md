# Conn Server upkeep

Run `tools/check.sh` from `conn/apps/server`. It uses native Rust tests, checked-in
recordings, fake providers and recording stubs. No check calls a model.

## When the checks run

- The monorepo's root `.github/workflows/ci.yml` decides from the full diff which checks run
  (`tools/ci-plan/surfaces.py`, shared with `monorepo/check.py`). It selects the Conn Server
  when a change touches `conn/apps/server/**`, `conn/rustfmt.toml`, `conn/.cargo/`, a crate
  the server uses through a path dependency, Orbit's NATS wire (`crates/proto/`,
  `crates/gateway-websockets/`), the release workflow's toolchain pin, or the CI definitions.
  A main push runs what its diff selects, unless a pull request already proved the same tree.
- `conn-server-checks.yml` (`tools/check.sh`), called by `ci.yml`: two jobs, `--group rust`
  (format, clippy, tests, decode check, hub-api, cargo deny, sealed run) and
  `--group flows` (release build with every example, capabilities, orbit-flow,
  instances-flow). Both end with the canary. Its `Conn Server checks` job fails unless both
  passed, and `ci.yml`'s single `Required checks` job fails unless that call passed.
- `conn-server-ci.yml` (production musl build), called by `ci.yml` after the checks pass.
- `.github/workflows/conn-server-release.yml`: a `conn-server-v*` tag builds a release; publishing
  stays off until approved (`tools/release/README.md`). `--group rust` also runs the release
  tools' tests.

Only main pushes save Rust caches. Each check has a timeout that stops its process group;
each CI job also has a time limit.

## Frozen files

Conn maintains the [frozen files](../README.md#frozen-files) by hand. Cover each change
with a native test. Preserve the recorded sessions and provider test data when adding
a case. A synthetic transcript should identify which behavior it exercises.

## Models

A new model needs no change here: the Hub's catalog brings it, with its effort levels and
context size, and the vendor's CLI reports what it runs ([Models](../README.md#models)). Do not
add a model list, a minimum CLI version or a per-model option. Claude's own options follow one
rule for every Claude model (`finish_models` in `crates/conn-provider-claude/src/status.rs`).

After a change to selection or resolution, extend the tests in
`crates/conn-provider/src/manifest.rs` and in the provider concerned.

```sh
cargo test --locked --offline -p conn-provider -p conn-provider-acp -p conn-provider-codex -p conn-provider-claude
cargo test --locked --offline -p conn-server model_
```

## Provider releases

Review vendor CLI and SDK changes against the supported protocol. For Claude SDK changes,
update the exact dependency and lockfile in `helpers/sdk-host`, then run `npm ci` there.
Run the native provider tests and `tools/check.sh --group flows` from the server directory.
The instance flow uses the installed SDK host with stub executables.

After a change to the name Conn gives a provider (Codex's originator, `CLAUDE_CODE_ENTRYPOINT`, ACP's
`clientInfo`), or to a CLI's major version, run `node tools/upkeep/client-identity.mjs --server <binary>`.
It takes one short live turn per CLI in a temporary home and prints the name each received, how it answered,
its models and which model cache it uses. Commit the change first, then its output as
[client-identity.json](client-identity.json): `commit` and `cratesTree` name the code it ran.

## When a check is red

| Failed check | Usual cause | Fix |
| --- | --- | --- |
| `cargo test` in `scopes` | A payload-dependent scope rule changed | Follow `from_payload` and `HAND_PAYLOAD_RULES` in `scopes.rs`. |
| `cargo test engine_commands` | A command type the engine handles was dropped or renamed in the contract | Follow the rename in `crates/conn-engine/src/commands/mod.rs`. |
| `capabilities` | The contract has a new capability flag, or a method was registered whose flag is still off | Give the flag a row in `crates/conn-server/tools/capabilities.json` that says what proves it. Turn the flag on in `environment.rs` only when the server serves what it promises; until then the row carries `off` with the reason. |
| `cargo clippy`, `cargo test`, `release build` | A changed method type | Follow the change in `crates/conn-server/src/methods`. |
| `cargo deny` | A new advisory | Plan the crate change; add a dated exception to `deny.toml` only with a reason. |

## Rehearsing on a copy of a state folder

A Conn Server started on a copy of an upstream home imports the threads that were running there and,
like the upstream server after a restart, continues them. On a copy that repeats the original's work
(git pushes, PRs) while the original still runs. Start every copy with `CONN_SERVER_INERT=1`:
no providers, no run recovery, no checkpoints, no scheduled-task timer or webhooks, no task
followers, peer links, pull request sweeps or actions, and the sessions carried from upstream are
dropped, so the original's clients cannot reach the copy. Imports, pairing and every read
still work for a client paired with the copy itself. The real switch runs without it, so
in-flight runs continue as after an upstream restart (`crates/conn-engine/src/restart.rs`).
