# Codex CLI

Use the `codex` pin in [core.yaml](../../../../../crates/core-yaml/core.yaml) and the existing [shared asset resolver](../../../../../crates/core-yaml/src/bin/nightly/asset.rs). Match the [stable `openai/codex` release](https://api.github.com/repos/openai/codex/releases/latest) tag `rust-v<version>`, exact `codex-package-x86_64-unknown-linux-musl.tar.gz` URL and release asset SHA-256. Check the control against its pin. Keep the whole package, including helper binaries. Verify `codex-package.json` target, version and entrypoint.

In `crates/conn-provider-codex/src/` follow `launch.rs`, `client.rs` and `session.rs`. Set `config.binaryPath` to the staged `bin/codex` and `homePath` to a private Codex home. Check `T3CODE_CODEX_LAUNCH_ARGS` precedence over `launchArgs`. Observe `codex app-server` over stdio through initialize, thread load, turn and completion.

Use `node tools/upkeep/codex-proof.mjs --help` for the isolated Linux invocation with one Station binary and two version, digest and archive triples. Confirm the mapped app-server executable during the request. If the pin equals the candidate, label a previous-stable comparison historical.

- Require explicit `reasoningEffort` through thread start, resume and fork (`config.model_reasoning_effort`), `turn/start` (`effort` and collaboration settings), then `reasoning.effort` in the loopback `POST /v1/responses`. Check the actual model, assistant text and one terminal provider turn and run.
- For the fresh-thread proof on `gpt-6-astra`, select high, omit it to expose the medium default, then restore high. Require rejection of the wrong child and wrong effort. This checks sensitivity. Cover resume and fork separately. Replay interruption, approval denial, compaction and context restoration across 0.171 when affected.

From `conn/apps/server/` run the native checks first. The last two commands compare T3 stubs with a prepared checkout.

```sh
cargo test --locked -p conn-provider-codex replay_tests
cargo test --locked -p conn-provider-codex threads_and_turns_run_at_the_selected_or_catalog_default_effort
cargo test --locked -p conn-provider-codex a_fork_sends_its_own_model_and_cwd
node crates/conn-provider-codex/tools/conformance.mjs
node crates/conn-provider-codex/tools/probe-conformance/run.mjs
```
