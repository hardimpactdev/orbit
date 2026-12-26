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

1. **Listing.** Conn Server's model list, read from the pinned CLI, shows the exact ID with every documented level.
2. **Launch by exact ID.** A thread launched with `modelSelection.model` set to the exact ID reaches the stand-in with that ID. Another ID is a finding.
3. **Effort levels.** Each documented level reaches the stand-in in that CLI's own field. Without a chosen level the documented default applies. `none` is a level to choose and check, not an omitted one.
4. **Full turn.** The turn returns the exact stand-in answer and records one completed run in Conn Server.

### Claude

Take the CLI version, URL and SHA-256 from `packages.claude-code` in `core.yaml`, and the SDK version, `resolved` URL and `integrity` from `helpers/sdk-host/package-lock.json`. Download both into a new directory outside the checkout. From `conn/apps/server/`:

```sh
tools/upkeep/claude-proof.sh --self-test
tools/upkeep/claude-proof.sh --model "${MODEL:?}" --efforts low,medium,high,xhigh,max --default-effort medium \
  "${CONN_SERVER:?}" "${CLI_VERSION:?}" "sha256:${CLI_SHA256:?}" "${ARCHIVES:?}/claude-code.tgz" \
  "${SDK_VERSION:?}" "${SDK_INTEGRITY:?}" "$ARCHIVES/claude-agent-sdk.tgz"
```

Pass the documented levels and default. Use `--efforts none --default-effort none` for a model without levels. The proof runs its full scenario (tools, MCP consent, streaming, interrupt, cold resume) once per two levels, then reads Conn Server's list with the Claude status probe on. `listing:model:model-listed` means Claude Code does not report the ID, because Conn Server keeps no model list of its own and the proof has no Hub catalog. Claude Code reports only the newest release of each family. For a new release, update the CLI: until then the family name stays on the older release, and only the exact ID from the Hub's catalog runs the new one.

### Codex

Take the version, URL and SHA-256 from `packages.codex`. From `conn/apps/server/`:

```sh
tools/upkeep/codex-proof.sh --self-test
tools/upkeep/codex-proof.sh --model "${MODEL:?}" --efforts low,medium,high --default-effort medium \
  "${CONN_SERVER:?}" "${CODEX_VERSION:?}" "${CODEX_SHA256:?}" "${ARCHIVES:?}/codex.tar.gz"
```

Codex runs with Orbit's provider shape and reads the ID from the stand-in's `/v1/models?client_version=` catalogue, as it does through the AI Router. A model outside its bundled catalog is listed only this way. The proof runs one turn per level and one without a level. Codex sends `ultra` as `max`, `persistent` as `disabled` and every other level, `none` included, by name. The proof expects that.

### Antigravity

There is no scripted package proof. Follow the stand-in steps in the [Antigravity guide](antigravity.md) with the pinned `agy`. The ID and its levels are separate inputs: keep the ID `agy` lists (`gemini-4-neon`) and choose a level through its `thought_level` option. An ID such as `gemini-4-neon-xhigh` is a level variant that Google's service offers to the router. Never launch it in place of the base ID: that skips the option Conn uses.

1. **Listing.** After `session/set_config_option` for `model`, `agy` returns the exact ID as `currentValue` and a `thought_level` option with every documented level. `agy` 1.6.2 lists only the models built into it. An ID it refuses needs a newer `agy`; without one, leave the model out.
2. **Default.** Launch with `modelSelection` `{"model": "<id>"}` and no options. The request must carry the documented default, which is also the option's `currentValue`.
3. **Each level.** Launch with `"options": [{"id": "thought_level", "value": "<level>"}]`. Conn sets the model first and then writes the option (`configure` in `session.rs`, `thinking_write` in `antigravity.rs`).
4. **Request.** For each turn the stand-in must receive one `POST /v1beta/models/<id>:streamGenerateContent` with the base ID in the path and the level in capitals in `generationConfig.thinkingConfig.thinkingLevel`. `agy` can also send a title request for another model on the first turn: ignore it.

Then run the guide's native cases unchanged. `an_antigravity_turn_applies_the_chosen_thinking_level` replays the separate option write.

### Grok

There is no scripted package proof. Follow the stand-in steps in the [Grok guide](grok.md) with the pinned CLI, and a fresh thread per level. Add the exact ID to the disposable stand-in's `GET /v1/models` with its documented levels in `reasoning_efforts`. Launch with `modelSelection.model` set to the ID and the `reasoningEffort` option set to each level, and once without the option. `POST /v1/responses` must carry the ID and the level in `reasoning.effort`. For the level `none`, Grok 2.0.25 sends no `reasoning` field, so check that no other level appears. Then run the guide's native cases unchanged.

For both, record the observed list, request model, level and terminal state, and label the evidence stub conformance.

Exit codes are those of the release proofs: `0` passed, `1` a finding, `2` a setup or isolation failure.

## Every provider: the AI Router

Run the [AI Router check](ai-router.md#check-a-proposed-model) with the ID and its levels, on the approved router or on the candidate from the same list. It proves that this router lists the ID the way the CLI reads it, sends the turn upstream as the same model and keeps each level.

## Claude and the AI Router

CLIProxyAPI reports its own Claude Code version to Anthropic for subscription accounts. A new Claude model can require a newer Claude Code than that. Compare the version the [AI Router check](ai-router.md#check-a-proposed-model) reports (`router-claude-code` under `candidate.client_versions`) with the model's documented minimum:

- At or above the minimum: the model can ship with the approved router.
- Below the minimum: the model needs a router release that reports a high enough version, in the same change. Without one, leave the model out and say so.

## Approve it

Change `approved.models.<provider>.<family>` and add the model's list price under `approved.model-prices.<id>`. `Recipe::parse` refuses an approved model without a price. A list with only a new model changes just those entries, plus any repair it needed.

Take the rates from the vendor's pricing page, in USD per million tokens, and never guess them:

| Field | Value |
| --- | --- |
| `effective-from` | RFC 3339 UTC time the price applies from, such as `"2025-01-01T00:00:00Z"` for a model that has had one price |
| `input`, `cached-input`, `output` | standard tier, short context |
| `cache-creation` | the shortest cache write (5 or 30 minutes), or `0.0` when the vendor charges none |
| `source-url` | the pricing page |

Keep the price of the model it replaces: earlier tasks ran on it. The Hub adds each price to `model_prices` once and never changes a row it has, so a corrected or changed price needs a later `effective-from`.

Record in the pull request the ID, its source, its price and pricing page, its effort levels, each CLI's checks and exit codes, and for Claude the minimum and reported Claude Code versions. Model quality and live vendor behavior stay unproven until the rollout.
