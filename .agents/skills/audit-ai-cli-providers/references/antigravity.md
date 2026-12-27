# Antigravity CLI

Use the `agy` pin in [core.yaml](../../../../crates/core-yaml/core.yaml) and Google’s [Linux amd64 updater manifest](https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/linux_amd64.json). Verify its version, Google Storage build URL ending in `/linux-x64/cli_linux_x64.tar.gz` and archive SHA-512 (checking the pinned tarball SHA-256 too for the `agy` control). Never run a remote installer or substitute the editor or upstream’s managed runtime.

Reuse `crates/conn-provider-acp/src/antigravity.rs`, `antigravity_provider.rs`, `session.rs`, `tools.rs` and `testdata/antigravity/turns.json`. Set the enabled `antigravity` instance’s `config.binaryPath` explicitly to the staged CLI. Verify `agy acp` and the private `GEMINI_HOME`. Set `config.authMethod` to `gemini-api-key`, supply a synthetic `config.apiKey` and set `GOOGLE_GEMINI_BASE_URL` to the loopback Gemini endpoint. Confirm the child uses `GEMINI_API_KEY` and reaches only that endpoint, without exposing key material.

1. Check `initialize`, `authenticate`, `session/new` and prompt. From 1.5.26 and for unknown versions, require `_meta.antigravity.eagerMcpServers` to name each supplied Conn server. Older versions load eagerly. Preserve the bearer-free stdio `acp-mcp-bridge`.
2. Inspect tool declarations in the **first** model request for a known Conn tool before any search or follow-up. Return a synthetic call and check the bridge result and turn completion. Session metadata or a lazy `call_mcp_tool` alone cannot prove first-turn visibility.
3. For a new model, check the listed ID, its `thought_level` choices and its default as in [New models](models.md#antigravity). Replay thinking-level selection, executed model, missing-session recovery, permission replies, mid-turn tool updates and exit cleanup as affected. Check support on both sides of the eager-loading boundary.

From `conn/apps/server/` run the native checks.

```sh
cargo test --locked -p conn-provider-acp antigravity
cargo test --locked -p conn-provider-acp agy_1_5_26_eager_and_lazy_conn_calls_resolve
cargo test --locked -p conn-server a_posted_antigravity_instance_becomes_available_without_a_restart
node crates/conn-provider-acp/tools/antigravity-conformance.mjs
```
