# Codex CLI

Use the `codex` pin in [core.yaml](../../../../../crates/core-yaml/core.yaml) and the existing [shared asset resolver](../../../../../crates/core-yaml/src/bin/nightly/asset.rs). Match the [stable `openai/codex` release](https://api.github.com/repos/openai/codex/releases/latest) tag `rust-v<version>`, exact `codex-package-x86_64-unknown-linux-musl.tar.gz` URL and release asset SHA-256. Check the control against its pin. Keep the whole package, including helper binaries. Verify `codex-package.json` target, version and entrypoint.

In `crates/conn-provider-codex/src/` follow `launch.rs`, `client.rs` and `session.rs`. Set `config.binaryPath` to the staged `bin/codex` and `homePath` to a private Codex home. Check `T3CODE_CODEX_LAUNCH_ARGS` precedence over `launchArgs`. Observe `codex app-server` over stdio through initialize, thread load, turn and completion.

## Run the isolated fresh-thread proof

From `conn/apps/server/` use [the launcher](../../../../apps/server/tools/upkeep/codex-proof.sh) on a dedicated Linux x86_64 Orbit feature Instance. It needs the Orbit Node runtime, a static Station binary, GNU tar and noninteractive sudo for private namespaces and a temporary root. Run the launcher as the ordinary user. If isolation fails, stop and report the gap.

The following commands reproduce the 2026-12-14 scanner pair on Instance 175. For another pair, replace the server path, versions and trusted archive digests with the inputs under review. If the pin equals the candidate, label a previous-stable comparison historical.

```bash
(
  set -eu
  umask 077
  tools/upkeep/codex-proof.sh --self-test
  dir=$(/usr/bin/mktemp -d /tmp/codex-packages.XXXXXXXX)
  trap '/usr/bin/rm -rf -- "$dir"' EXIT
  for v in 0.177.1 0.177.4; do
    /usr/bin/curl -qfsSL --retry 2 --max-time 150 \
      "https://github.com/openai/codex/releases/download/rust-v$v/codex-package-x86_64-unknown-linux-musl.tar.gz" \
      -o "$dir/$v.tar.gz"
  done
  pair=(
    /opt/conn-server/0.7.3/conn-server
    0.177.1 adddda54e486a41e38b700771d4bb0da1a1d51cc77a2b57dbd0ebfb08f06abf3 "$dir/0.177.1.tar.gz"
    0.177.4 5723c51c71532ed4b14f842a1378b1662ec893164613f639aa61a6bdb13248e9 "$dir/0.177.4.tar.gz"
  )
  tools/upkeep/codex-proof.sh "${pair[@]}"
  tools/upkeep/codex-proof.sh --object-options "${pair[@]}"
)
```

The launcher creates a loopback-only network and a private filesystem with the required binaries, libraries, proof inputs and disposable state. It drops privileges before unpacking inputs and running Node. The self-test verifies that an external canary is invisible, elevation fails and no new privileges are available. Each real run checks the mapped app-server path, version, SHA-256, UID and privilege restrictions during the request.

The [installer](../../../../../crates/agent/src/executor/roles/runtime/agent_cli.rs) requires a regular manifest and executable regular files at `bin/codex` and `bin/codex-code-mode-host`. The proof rejects all archive links, including internal links, and unsafe paths before extraction. The self-test rejects a missing or non-executable helper, an external symlink and a directory entrypoint. It also rejects completions for another run and duplicate terminal outcomes, including failed then completed, for both the provider turn and run.

**Observed on Station 0.7.3.** Both releases sent `gpt-6-astra` with high, medium and high effort in the array, omitted and restored cases (exit 0). Both sent medium for the MCP object form `{ "reasoningEffort": "high" }` (exit 1, two mismatches). Each turn made one synthetic request, returned one assistant answer and recorded exactly one terminal provider turn and one terminal run for the launched run ID, both completed. The object-form failure affects the control too. Keep the high assertion. Exit 2 means setup or another check prevented a complete comparison.

## Extend coverage when needed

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
