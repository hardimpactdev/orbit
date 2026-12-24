# New models

A new model is one exact ID for one family of one provider, for example `opus: claude-opus-5-6`. It is approved in `approved.models.<provider>.<family>` in [core.yaml](../../../../crates/core-yaml/core.yaml). The family table is `FAMILIES` in [approved.rs](../../../../crates/core-yaml/src/approved.rs). The Hub's AI Router catalog uses the same table, and its test requires each approved ID to parse as a native release of its family.

Take the ID, its effort levels and, for Claude, its minimum Claude Code version from the vendor's model documentation. Never guess them from a release note, a display name or an alias.

## Affected CLIs

| Provider | CLI | Driver | Proof that sends a turn |
| --- | --- | --- | --- |
| `claude` | Claude Code with the Agent SDK | `conn-provider-claude`, `helpers/sdk-host` | [Claude](claude.md) |
| `codex` | Codex | `conn-provider-codex` | [Codex CLI](codex.md) |
| `antigravity` | Antigravity (`agy`) | `conn-provider-acp` | [Antigravity CLI](antigravity.md) |
| `grok` | Grok Unified | `conn-provider-acp` | [Grok CLI Unified](grok.md) |

Check the model with the CLI version this change approves for that provider: the new pin if the list also updates the CLI, else the current pin. An update with only a new model compares no releases. It runs one verified release, and the model ID, its documented effort levels and its default are arguments. Nothing in the checkout changes until the model is approved, so a report-only run uses the same commands.

## Checks per affected CLI

Each check runs against the provider's stand-in service, never a vendor:

1. **Listing.** Station's model list, read from the pinned CLI, shows the exact ID with every documented level.
2. **Launch by exact ID.** A thread launched with `modelSelection.model` set to the exact ID reaches the stand-in with that ID. Another ID is a finding.
3. **Effort levels.** Each documented level reaches the stand-in in that CLI's own field. Without a chosen level the documented default applies.
4. **Full turn.** The turn returns the exact stand-in answer and records one completed run in Station.

### Claude

Take the CLI version, URL and SHA-256 from `packages.claude-code` in `core.yaml`, and the SDK version, `resolved` URL and `integrity` from `helpers/sdk-host/package-lock.json`. Download both into a new directory outside the checkout. From `conn/apps/server/`:

```sh
tools/upkeep/claude-proof.sh --self-test
tools/upkeep/claude-proof.sh --model "${MODEL:?}" --efforts low,medium,high,xhigh,max --default-effort medium \
  "${STATION:?}" "${CLI_VERSION:?}" "sha256:${CLI_SHA256:?}" "${ARCHIVES:?}/claude-code.tgz" \
  "${SDK_VERSION:?}" "${SDK_INTEGRITY:?}" "$ARCHIVES/claude-agent-sdk.tgz"
```

Pass the documented levels and default. Use `--efforts none --default-effort none` for a model without levels. The proof runs its full scenario (tools, MCP consent, streaming, interrupt, cold resume) once per two levels, then reads Station's list with the Claude status probe on. `listing:model:model-listed` means neither the CLI nor Station's catalog knows the ID. Repair it in `crates/conn-provider-claude/src/model_catalog.json`, or update the CLI.

### Codex

Take the version, URL and SHA-256 from `packages.codex`. From `conn/apps/server/`:

```sh
tools/upkeep/codex-proof.sh --self-test
tools/upkeep/codex-proof.sh --model "${MODEL:?}" --efforts low,medium,high --default-effort medium \
  "${STATION:?}" "${CODEX_VERSION:?}" "${CODEX_SHA256:?}" "${ARCHIVES:?}/codex.tar.gz"
```

Codex runs with Orbit's provider shape and reads the ID from the stand-in's `/v1/models?client_version=` catalogue, as it does through the AI Router. A model outside its bundled catalog is listed only this way. The proof runs one turn per level and one without a level. Codex sends `ultra` as `max` and `persistent` as `disabled`, and the proof expects that.

### Antigravity and Grok

These have no scripted package proof. Follow the stand-in steps in the [Antigravity](antigravity.md) or [Grok](grok.md) guide with the pinned CLI. Add the exact ID to the disposable stand-in's model list and use it as `modelSelection.model`. Repeat the turn per documented level; an Antigravity level is part of the model ID. Then run the guide's native cases unchanged. Record the observed list, request model, level and terminal state, and label the evidence stub conformance.

Exit codes are those of the release proofs: `0` passed, `1` a finding, `2` a setup or isolation failure.

## Every provider: the AI Router

Run the [AI Router check](ai-router.md#check-a-proposed-model) with the ID and its levels, on the approved router or on the candidate from the same list. It proves that this router lists the ID the way the CLI reads it, sends the turn upstream as the same model and keeps each level.

## Claude and the AI Router

CLIProxyAPI reports its own Claude Code version to Anthropic for subscription accounts. A new Claude model can require a newer Claude Code than that. Compare the version the [AI Router check](ai-router.md#check-a-proposed-model) reports (`router-claude-code` under `candidate.client_versions`) with the model's documented minimum:

- At or above the minimum: the model can ship with the approved router.
- Below the minimum: the model needs a router release that reports a high enough version, in the same change. Without one, leave the model out and say so.

## Approve it

Change only `approved.models.<provider>.<family>`. A list with only a new model changes just that line, plus any repair it needed. Record in the pull request the ID, its source, its effort levels, each CLI's checks and exit codes, and for Claude the minimum and reported Claude Code versions. Model quality and live vendor behavior stay unproven until the rollout.
