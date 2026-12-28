# Provider audit evidence, 28 December 2026: AI Router 8.1.40

Results of the checks in [audit-ai-cli-providers](../../../.agents/skills/audit-ai-cli-providers/SKILL.md) for a list of one update: an AI Router release, which passed and is approved. It is the second list of the day. The first is in [evidence-2026-12-28.md](evidence-2026-12-28.md). No vendor account, real key or live service took part.

Platform: Linux x86_64 feature Instance. No Conn Server took part: the list holds no CLI, SDK or model.

## Updates

| Item | Old | New | Channel |
| --- | --- | --- | --- |
| AI Router (CLIProxyAPI) | 8.1.39 | 8.1.40 | GitHub latest release, neither draft nor prerelease |

The SHA-256 of the downloaded `CLIProxyAPI_8.1.40_linux_amd64.tar.gz` is `12f37b25f34401284bb98c6848a96abd817fe54c2df86f698b80ba0e4e485d62`. The update list, the GitHub API asset digest and the release's `checksums.txt` give the same value. The downloaded control, 8.1.39, matched its old pin `006c1888aa6e1f7cb6f4ae362fc73671a858a39b7167fa9edabc50df5b74055b`.

## Checks

Commands run from the monorepo root. `$A` is a folder outside the checkout with both archives.

### AI Router: isolated stand-in router check

`python3 -m unittest discover -s tools/provider-proofs/ai-router-release -v`: exit 0, 19 tests.

```sh
tools/provider-proofs/ai-router-release/check.sh \
  --control-archive $A/CLIProxyAPI_8.1.39_linux_amd64.tar.gz \
  --candidate-version 8.1.40 --candidate-sha256 12f37b25f34401284bb98c6848a96abd817fe54c2df86f698b80ba0e4e485d62 \
  --candidate-archive $A/CLIProxyAPI_8.1.40_linux_amd64.tar.gz
```

Exit 0. Full report:

```json
{
  "result": "passed",
  "evidence": "isolated stand-in check: no vendor account, real key or egress",
  "control": {
    "version": "8.1.39",
    "failures": [],
    "client_versions": {
      "claude": "claude-cli/2.1.354 (external, cli)",
      "codex": "codex-tui/0.154.0 (Mac OS 26.5.2; arm64) iTerm.app/3.6.11 (codex-tui; 0.154.0)",
      "antigravity": "antigravity/hub/2.40.0 (aidev_client; os_type=darwin; arch=arm64; cl=1042482837)",
      "grok": "grok-cli/2.0.25",
      "router-claude-code": "2.1.354"
    },
    "upstream_models": {}
  },
  "candidate": {
    "version": "8.1.40",
    "failures": [],
    "client_versions": {
      "claude": "claude-cli/2.1.354 (external, cli)",
      "codex": "codex-tui/0.154.0 (Mac OS 26.5.2; arm64) iTerm.app/3.6.11 (codex-tui; 0.154.0)",
      "antigravity": "antigravity/hub/2.40.0 (aidev_client; os_type=darwin; arch=arm64; cl=1042482837)",
      "grok": "grok-cli/2.0.25",
      "router-claude-code": "2.1.354"
    },
    "upstream_models": {},
    "proposed_models": []
  },
  "client_version_changes": {}
}
```

### AI Router: source review

The comparison of `v8.1.39` with `v8.1.40` on GitHub has 6 commits, one of them only documentation. The file list and the patches closest to Orbit's use were read, not every patch. What touches Orbit:

- Configuration: no file under `internal/config` or `sdk/config` changed.
- Management API: `credentials` now takes `last_refresh` from the stored credential when it has one. The Hub's collector does not read that field. `credentials/status` can now answer `409` when a Codex credential on disk changed its kind. The Hub already reports every unsuccessful answer other than `404` as a failed switch, so it needs no change.
- Credential refresh: the last refresh time survives restarts, and a Codex credential that is newer on disk is adopted instead of overwritten. The stand-in check does not refresh credentials, so this is unproven here.
- Cooldown: when every account for a model is cooling down, the reset fields in the error body now name the earliest recovery of the pool, as `Retry-After` already did. The stand-in check does not exhaust accounts, so this is unproven here.
- Antigravity: the system instruction keeps `<`, `>` and `&` unescaped. Listing and one streamed turn per approved model passed.
- Codex: inline audio is rewritten for OpenAI's API hosts too, not only for the ChatGPT backend. The stand-in check sends no audio.

## Repairs

None were needed.

## Left out

Nothing. The list holds no other item.

## AI Router

Router 8.1.40 reports Claude Code 2.1.354 to Anthropic, the same as 8.1.39. This update adds no Claude model, so no documented minimum applies.

## Unproven

- Real vendor accounts, OAuth refresh, quotas, rate limits and failover between accounts. The rollout sends the first real messages after the merge.
- The Hub relay, the Instance forwarder and the router's Management API against the real 8.1.40 binary.
