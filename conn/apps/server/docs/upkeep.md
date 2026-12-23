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
  (format, clippy, tests, decode check, gateway-api, cargo deny, sealed run) and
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

## Model catalogs

1. Confirm the model IDs, supported options and minimum CLI version against the vendor's
   release notes and CLI or SDK. Record that evidence with the change.
2. Edit the affected provider in `crates/conn-server/src/model_manifest/bundled.json`.
   Keep Conn's Grok entry and unrelated providers intact. Check profiles, defaults, model
   options and CLI version ranges. Update `crates/conn-provider/src/offline_families.json`
   for cold starts and reserved family keys.
3. Edit the corresponding provider catalog by hand. Keep each default on a listed model.

   | Provider | File under `crates/` | Check |
   | --- | --- | --- |
   | Antigravity | `conn-provider-acp/src/antigravity_catalog.json` | Chat default, slugs and current or legacy status |
   | Codex | `conn-provider-codex/src/model_catalog.json` | Chat default, names, status, capabilities and minimum CLI versions |
   | Claude | `conn-provider-claude/src/model_catalog.json` | Aliases, boolean options and the API model, effort and settings for each selection |

4. Add or update a native regression for selection, compatibility or fallback behavior.
   Exercise both the bundled defaults and the catalog supplied by Orbit where applicable.
   Run the provider and server tests from `conn/apps/server`.

   ```sh
   cargo test --locked --offline -p conn-provider -p conn-provider-acp -p conn-provider-codex -p conn-provider-claude
   cargo test --locked --offline -p conn-server model_manifest
   ```

## Provider releases

Review vendor CLI and SDK changes against the supported protocol. For Claude SDK changes,
update the exact dependency and lockfile in `helpers/sdk-host`, then run `npm ci` there.
Run the native provider tests and `tools/check.sh --group flows` from the server directory.
The instance flow uses the installed SDK host with stub executables.

## When a check is red

| Failed check | Usual cause | Fix |
| --- | --- | --- |
| `cargo test` in `scopes` | A payload-dependent scope rule changed | Follow `from_payload` and `HAND_PAYLOAD_RULES` in `scopes.rs`. |
| `cargo test engine_commands` | A command type the engine handles was dropped or renamed in the contract | Follow the rename in `crates/conn-engine/src/commands/mod.rs`. |
| `capabilities` | The contract has a new capability flag, or a method was registered whose flag is still off | Give the flag a row in `crates/conn-server/tools/capabilities.json` that says what proves it. Turn the flag on in `environment.rs` only when the server serves what it promises; until then the row carries `off` with the reason. |
| `cargo clippy`, `cargo test`, `release build` | A changed method type | Follow the change in `crates/conn-server/src/methods`. |
| `cargo deny` | A new advisory | Plan the crate change; add a dated exception to `deny.toml` only with a reason. |

## Rehearsing on a copy of a state folder

A Conn Server started on a copy of a T3 home imports the threads that were running there and,
like the T3 server after a restart, continues them. On a copy that repeats the original's work
(git pushes, PRs) while the original still runs. Start every copy with `CONN_SERVER_INERT=1`:
no providers, no run recovery, no checkpoints, no scheduled-task timer or webhooks, no task
followers, peer links, pull request sweeps or actions, and the sessions carried from T3 are
dropped, so the original's clients cannot reach the copy. Imports, pairing and every read
still work for a client paired with the copy itself. The real switch runs without it, so
in-flight runs continue as after a T3 restart (`crates/conn-engine/src/restart.rs`).
