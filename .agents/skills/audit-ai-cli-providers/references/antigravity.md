# Antigravity CLI

Use the `agy` pin in [core.yaml](../../../../crates/core-yaml/core.yaml) and Google’s [Linux amd64 updater manifest](https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/linux_amd64.json). Verify its version, Google Storage build URL ending in `/linux-x64/cli_linux_x64.tar.gz` and archive SHA-512 (checking the pinned tarball SHA-256 too for the `agy` control). Never run a remote installer or substitute the editor or upstream’s managed runtime.

Reuse `crates/conn-provider-acp/src/antigravity.rs`, `antigravity_provider.rs`, `session.rs`, `tools.rs` and `testdata/antigravity/turns.json`. Set the enabled `antigravity` instance’s `config.binaryPath` explicitly to the staged CLI. Verify `agy acp` and the private `GEMINI_HOME`. Set `config.authMethod` to `gemini-api-key`, supply a synthetic `config.apiKey` and set `GOOGLE_GEMINI_BASE_URL` to the loopback Gemini endpoint. Confirm the child uses `GEMINI_API_KEY` and reaches only that endpoint, without exposing key material.

1. Check `initialize`, `authenticate`, `session/new` and prompt. For every version, known or not, require that `session/new` leaves the loading of Conn's tools to `agy`: `_meta.antigravity` holds only the `systemPrompt` append and, for the versions that need it, `disabledTools`. With neither, no `_meta` is sent. Preserve the bearer-free stdio `acp-mcp-bridge`.
2. Load Conn's tools on demand. Serve the full Conn catalog from the bridge and return a synthetic `call_mcp_tool` call with `ServerName` `conn` and `ToolName` `schedule_task`. Require the call to reach the bridge, its result to return to the model and the turn to complete. `tool schedule_task is not enabled for server conn` is a failure: `agy` dropped the tool from its token budget. Session metadata or a tool declaration alone does not prove that a tool can be called.
3. For a new model, check the listed ID, its `thought_level` choices and its default as in [New models](models.md#antigravity). Replay thinking-level selection, executed model, missing-session recovery, permission replies, mid-turn tool updates and exit cleanup as affected.

From `conn/apps/server/` run the native checks.

```sh
cargo test --locked -p conn-provider-acp antigravity
cargo test --locked -p conn-provider-acp agy_1_5_26_eager_and_lazy_conn_calls_resolve
cargo test --locked -p conn-server a_posted_antigravity_instance_becomes_available_without_a_restart
node crates/conn-provider-acp/tools/antigravity-conformance.mjs
```
