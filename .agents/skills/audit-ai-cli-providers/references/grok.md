# Grok CLI Unified

Use the `grok` pin in [core.yaml](../../../../crates/core-yaml/core.yaml) and [xAI’s Unified latest](https://x.ai/cli/unified/latest). Exclude Legacy and npm. Match `agent-host-<version>-linux-x86_64` to the filename and SHA-256 in its sibling `.sha256` file. Check the control against the `grok` pin at the time of the comparison.

xAI's CLI is the only reference for Grok: T3 retired Grok ACP in #46363. Keep Station’s driver, its fixtures and the `grok` entry in `bundled.json`. Check shared ACP changes upstream only as hints. Use `crates/conn-provider-acp/src/` (`flavor.rs`, `grok.rs`, `grok_status.rs`, `session.rs`), `testdata/grok` and `crates/conn-server/src/model_manifest.rs`. Set the enabled `grok` instance’s `config.binaryPath` to the staged binary. Observe `grok agent stdio` with the appropriate permission flags.

- Preserve AI Router semantics. Set `GROK_MODELS_BASE_URL` to the loopback base ending in `/v1` and `GROK_AUTH_PROVIDER_COMMAND` to `printf %s "$ROUTER_TOKEN"` with a synthetic sensitive variable. Never substitute `XAI_API_KEY` or allow hosted fallback. Check `initialize`, external-provider auth on authentication-required and `session/new` retry. Reject unintended browser login.
- Verify model discovery at `GET /v1/models` and inference at **`POST /v1/responses`** on the stand-in. Check the dummy authorization without logging it, requested model, streamed answer and terminal state. The crate README describes older chat-completions traffic. The server’s variable-forwarding test alone cannot establish Unified routing.
- **Use fresh threads only for Unified verification**, including each model and repeat. Check approval, MCP bridge and interrupt. Keep old resume and model-switch replays. Report continuity and live router behavior as separate unproven cases.

From `conn/apps/server/` run the native cases. The last command is the optional [T3 reference check](t3-comparison.md). It runs only at a T3 revision that still has `packages/provider-grok`, such as the checkpoint. `tools/audit.sh` skips it elsewhere.

```sh
cargo test --locked -p conn-provider-acp grok_transcripts_replay_as_in_t3
cargo test --locked -p conn-provider-acp session_new_authenticates_after_authentication_required
cargo test --locked -p conn-server a_posted_grok_instance_launches_the_cli_with_the_router_url_and_key
node crates/conn-provider-acp/tools/conformance.mjs
```
