# Claude Code and Claude Agent SDK

Track two independent npm stable releases. Resolve each exact version and tarball through the official registry, verify `dist.integrity` (SHA-512) before extraction and record the digest.

- **CLI** — Use [`@anthropic-ai/claude-code-linux-x64`](https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/latest) for Linux x64 glibc and the `claude-code` control in [core.yaml](../../../../../crates/core-yaml/core.yaml). Check the pinned tarball SHA-256 too. Flag platform publication lag.
- **SDK** — Compare [`@anthropic-ai/claude-agent-sdk`](https://registry.npmjs.org/@anthropic-ai/claude-agent-sdk/latest) with `helpers/sdk-host/package.json` and the exact module’s `version`, `resolved` and `integrity` in `package-lock.json` there. Preserve `.npmrc` exclusions. Optional bundled CLIs and the helper build lock are separate.

Run the control pair. Change only the CLI with the locked SDK, or only the SDK with the control CLI. When both change in this scan, test both single changes before the candidate pair. Restart the shared host between runs.

## Run the isolated 4-pair proof

From `conn/apps/server/` use [the launcher](../../../../apps/server/tools/upkeep/claude-proof.sh) on a dedicated Linux x86_64 Orbit feature Instance. It needs the Orbit Node runtime, GNU tar, git, a real `conn-server` binary and noninteractive sudo for private namespaces and a temporary root. Caller-side observation modes also use `curl` to fetch the exact pinned npm tarballs before entering the offline sandbox. Run the launcher as the ordinary user. It stages a private executable copy of the Station binary without mutating the source (a mode `0400` binary works as-is). If isolation fails, stop and report the gap.

Run the self-test first, then pass a saved `provider-releases` state file (validated by its SHA-256 checksum) or offline `--rerun` JSON outputs. Never use moving `latest` URLs, old scratch directories, installed CLIs or account config.

```bash
# From conn/apps/server/
tools/upkeep/claude-proof.sh --self-test
tools/upkeep/claude-proof.sh --from-state "${STATE:?}" "${STATION:?}"
```

To drive the proof from offline `provider-releases --rerun` outputs:

```bash
# Generate offline rerun JSON from the monorepo root (read-only against STATE)
dir=$(/usr/bin/mktemp -d /tmp/claude-rerun.XXXXXXXX)
trap '/usr/bin/rm -rf -- "$dir"' EXIT
dev/cargo.sh run --locked -p orbit-core-yaml --features provider-releases --bin provider-releases -- \
  --state "${STATE:?}" --rerun claude-code > "$dir/claude-code.json"
dev/cargo.sh run --locked -p orbit-core-yaml --features provider-releases --bin provider-releases -- \
  --state "${STATE:?}" --rerun claude-agent-sdk > "$dir/claude-agent-sdk.json"
(cd conn/apps/server && tools/upkeep/claude-proof.sh --from-rerun "$dir/claude-code.json" "$dir/claude-agent-sdk.json" "${STATION:?}")
```

For a fully offline run with pre-downloaded verified tarballs, pass the Station binary and all four `(VERSION INTEGRITY ARCHIVE)` triples directly (`tools/upkeep/claude-proof.sh --help`).

### Isolation, identity and exercised coverage

The launcher creates a loopback-only network (`ENETUNREACH` on external connect) and a private tmpfs root with only required binaries, shared libraries, proof inputs and disposable state. It drops to UID 60001 with `no-new-privs` and zero capabilities before verifying archive digests, inspecting tar entries (rejecting symlinks, hardlinks, traversals and paths outside `package/`), unpacking packages and running Node.

Each pair runs in its own fresh temporary `HOME`, `--state-dir`, git repository, unmodified `helpers/sdk-host` stage (asserting no bundled optional CLI packages or parent `node_modules`) and Station server:

- **First-query SDK identity** — A Node `module.registerHooks` trace injected only into `sdk-host/index.mjs` captures the actual import of `@anthropic-ai/claude-agent-sdk` from `drivers/claude.mjs`, checking parent URL, resolved path, package version and loaded source SHA-256 against the verified SDK tarball for both Session 1 and cold-resume Session 2.
- **CLI mapped executable identity** — Live `/proc` inspection during `/v1/messages` verifies Station’s `sdk-host` and `claude` descendants, `/proc/<pid>/exe` path and SHA-256 against the verified CLI archive, `CLAUDE_AGENT_SDK_VERSION`, `CLAUDE_CODE_ENTRYPOINT=t3-code`, UID 60001, `NoNewPrivs=1` and zero capabilities.
- **End-to-end Station flow** — Streaming (`streaming=1` paragraph snapshot followed by final `streaming=0` answer in `engine.sqlite`), denied and approved Bash tool side effects (`canUseTool`), field-less MCP consent elicitation (`mcp-elicitation` approval card accepted through Station and verified at a loopback stdio MCP server), follow-up effort change (`high` to `low`) and history on the same live processes, mid-stream `conn_thread_interrupt`, cold resume after Station restart (`--resume`, fresh processes, preserved history), single terminal outcomes in `engine.sqlite` and zero leftover processes on shutdown.
- **Negative controls** — `--self-test` verifies isolation and rejects tampered state checksums, `latest` URLs, archive integrity mismatches, non-executable or directory binaries, archive symlink escapes, bundled optional CLI shadowing, mismatched first-query SDK version/digest/importer, mismatched CLI path/digest/SDK env, missing integration evidence, missing streaming snapshots and duplicate terminal run outcomes. Live runs also assert mismatched CLI/SDK identities fail in flight.

**Observed on Instance 175 (2026-12-14).** On Station debug binary `06439c74a0cde72beccc69feb88c440b5436742d67fcdb0f0cbe4d429e38f455` (branch `station-provider-maintenance`, commit `6094678b`), all four combinations of Claude Code `2.1.337` / `2.1.346` and `@anthropic-ai/claude-agent-sdk` `0.3.321` / `0.3.346` passed (`exit 0`).

### Known gaps

- Uses synthetic loopback Messages SSE and stdio MCP fixtures only; proves no live Anthropic inference, real credentials, rate limits or model quality.
- **Required-field MCP elicitation form support remains unclaimed.** Only field-less consent elicitation (`requestedSchema: { type: "object", properties: {} }`) is supported as an approval card and exercised here; Station cancels forms with required arbitrary fields.
- Does not cover `CONN_CLAUDE_STATUS_PROBE=on`, blocking Stop hooks, late background notifications, model ledger restoration around CLI 2.1.280, `sdk-host` non-query helpers (`forkSession`, `getSessionMessages`, `getSubagentMessages`, `resolveSettings`) or SIGKILL teardown.

## Native replay and T3 checks

From `conn/apps/server/` run the native replay first. With T3 prepared, compare the lock, SDK against a stub CLI, and recorded transcripts. The pin check reads files only.

```sh
cargo test --locked -p conn-provider-claude replay_tests
node tools/sdk-pin.mjs
crates/conn-provider-claude/tools/conformance/run.sh
node crates/conn-provider-claude/tools/t3-replay/check.mjs
```
