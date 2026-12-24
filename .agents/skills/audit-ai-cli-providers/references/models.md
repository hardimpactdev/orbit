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

Check the model with the CLI version this change approves for that provider: the new pin if the list also updates the CLI, else the current pin.

## Checks per affected CLI

Each check runs against the provider's stand-in service, which offers the new ID next to the IDs it already serves:

1. **Listing.** The CLI's own model list, as Station reads it (provider status and catalog), shows the exact ID, and the Hub catalog places it in its family. Native cases: the provider's status and catalog tests (`status.rs` in the Claude and Codex crates, `grok_status.rs` and `antigravity_provider.rs` in `conn-provider-acp`) and `crates/conn-server/src/model_manifest.rs`.
2. **Launch by exact ID.** A thread launched with `modelSelection.model` set to the exact ID reaches the stand-in with that ID in the request: `model` in Messages and Responses, the model path segment for Gemini. A family alias resolving to a different ID is a finding.
3. **Effort levels.** Each documented level the CLI offers for the model reaches the stand-in request in that CLI's own field. The omitted level resolves to the documented default. A level the CLI drops or maps to another level is a finding.
4. **Full turn.** One turn streams at least two text deltas, completes once, and records one terminal provider turn and run in Station.

Use the provider's proof for 2–4. Proofs that name their model move to the new ID in the same change, together with their `--self-test` controls: `MODEL` in `conn/apps/server/tools/upkeep/claude-proof.mjs`, and `explicitModel` and the catalog expectations in `codex-proof.mjs`. Keep existing expectations for the models that stay. For Antigravity and Grok, add the ID to the stand-in model list the guide names and run the guide's native cases with it.

## Claude and the AI Router

CLIProxyAPI reports its own Claude Code version to Anthropic for subscription accounts. A new Claude model can require a newer Claude Code than that. Compare the version the [AI Router check](ai-router.md) reports (`router-claude-code` in its report) with the model's documented minimum:

- At or above the minimum: the model can ship with the approved router.
- Below the minimum: the model needs a router release that reports a high enough version, in the same change. Without one, leave the model out and say so.

Run the router check with the new ID in `approved.models` so the router lists it and streams a turn for it.

## Approve it

Change only `approved.models.<provider>.<family>`. A list with only a new model changes just that line, plus any proof expectation and repair it needed. Record in the pull request the ID, its source, its effort levels, each CLI's checks and exit codes, and for Claude the minimum and reported Claude Code versions. Model quality and live vendor behavior stay unproven until the rollout.
