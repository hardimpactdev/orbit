# Claude Code and Claude Agent SDK

Track two independent npm stable releases. Resolve each exact version and tarball through the official registry, verify `dist.integrity` (SHA-512) before extraction and record the digest.

- **CLI** — Use [`@anthropic-ai/claude-code-linux-x64`](https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/latest) for Linux x64 glibc and the `claude-code` control in [core.yaml](../../../../../crates/core-yaml/core.yaml). Check the pinned tarball SHA-256 too. Flag platform publication lag.
- **SDK** — Compare [`@anthropic-ai/claude-agent-sdk`](https://registry.npmjs.org/@anthropic-ai/claude-agent-sdk/latest) with `helpers/sdk-host/package.json` and the exact module’s `version`, `resolved` and `integrity` in `package-lock.json` there. Preserve `.npmrc` exclusions. Optional bundled CLIs and the helper build lock are separate.

Run the control pair. Change only the CLI with the locked SDK, or only the SDK with the control CLI. When both change in this scan, test both single changes before the candidate pair. Restart the shared host between runs.

Select a private `helpers/sdk-host/index.mjs` with `--sdk-host` so an adjacent bundled host cannot shadow it. Trace the actual import from `drivers/claude.mjs` at first query. Record loaded module path, version and digest. Follow `crates/conn-provider-claude/src/launch.rs` from `claudeAgent` instance `config.binaryPath` through `pathToClaudeCodeExecutable` and any wrappers to the mapped CLI. Check both identities in every run.

Point `ANTHROPIC_BASE_URL` at a loopback Messages fixture. Drive a Station turn through the official SDK. Check streamed text and tool input, `canUseTool` allow/deny and elicitation replies, interrupt and cleanup. Replay late background notifications, blocking Stop hooks and model ledger restoration around CLI 2.1.280. A direct probe uses the same SDK and CLI without Station. Never handcraft the SDK’s private protocol.

From `conn/apps/server/` run the native replay first. With T3 prepared, compare the lock, SDK against a stub CLI, and recorded transcripts. The pin check reads files only.

```sh
cargo test --locked -p conn-provider-claude replay_tests
node tools/sdk-pin.mjs
crates/conn-provider-claude/tools/conformance/run.sh
node crates/conn-provider-claude/tools/t3-replay/check.mjs
```
