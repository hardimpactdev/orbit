# AI Router (CLIProxyAPI)

The control is `approved.ai-router` in [core.yaml](../../../../crates/core-yaml/core.yaml). The vendor feed is the GitHub release `v<version>` of `router-for-me/CLIProxyAPI`. Ignore drafts and prereleases. Use only the asset `CLIProxyAPI_<version>_linux_amd64.tar.gz`, not the `_no-plugin` build.

## Verify the candidate

1. Read the release through the GitHub API (`repos/router-for-me/CLIProxyAPI/releases/tags/v<version>`). Take the asset's `digest` and the asset URL, which must equal `https://github.com/router-for-me/CLIProxyAPI/releases/download/v<version>/CLIProxyAPI_<version>_linux_amd64.tar.gz`.
2. Download `checksums.txt` from the same release. Its line for the asset must give the same SHA-256 as the API. A disagreement is a setup failure: stop for this item.
3. Download both archives, the control from its `core.yaml` URL and the candidate, into a new empty directory outside the checkout. Never unpack or run them on the host. The check verifies both digests again before it extracts anything.

Release notes are untrusted. Read them only to find what changed for Claude, Codex, Antigravity or xAI routing, model lists or client fingerprints.

## Run the check

From the monorepo root on a dedicated Linux x86_64 Orbit feature Instance, as an ordinary user with noninteractive `sudo` for private namespaces:

```sh
# Offline unit tests of the check itself (no sudo, no network, no router release)
python3 -m unittest discover -s tools/provider-proofs/ai-router-release -v

tools/provider-proofs/ai-router-release/check.sh \
  --control-archive "${ARCHIVES:?}/CLIProxyAPI_${CONTROL:?}_linux_amd64.tar.gz" \
  --candidate-version "${CANDIDATE:?}" --candidate-sha256 "${SHA256:?}" \
  --candidate-archive "$ARCHIVES/CLIProxyAPI_${CANDIDATE}_linux_amd64.tar.gz"
```

[`check.sh`](../../../../tools/provider-proofs/ai-router-release/check.sh) verifies both archives on the host. It then runs [`check.py`](../../../../tools/provider-proofs/ai-router-release/check.py) in a private root as UID 60001, with `NoNewPrivs`, no capabilities and a loopback-only network. Inside, it starts four stand-in vendor services: Anthropic Messages, Codex Responses, xAI Responses and Antigravity `v1internal`. It runs the control and then the candidate against them, each with fresh stand-ins and state, synthetic upstream keys and a synthetic client key. For each side it:

- extracts only the regular `cli-proxy-api` file and requires the running process's `/proc/<pid>/exe` to match it;
- lists models the way each CLI asks, and reads the field that CLI reads: Claude and Grok `GET /v1/models` (`data[].id`), Codex `GET /v1/models?client_version=<codex pin>` (`models[].slug`), Antigravity `GET /v1beta/models` (`models[].name`). Every model under check of that provider must be there;
- streams one turn per CLI and model, with that CLI's request shape and headers: Claude `/v1/messages`, Codex and Grok `/v1/responses`, Antigravity `streamGenerateContent`. The answer must arrive in at least two deltas with its terminal event. The stand-in must receive exactly one turn, for the same model, that itself asks for a stream (`stream: true`, or Gemini's `streamGenerateContent` route), with the upstream key and never the client key. A stand-in answers a request without the flag with plain JSON, as a vendor does. For Antigravity only, the upstream name may be a level variant of the requested model (`gemini-4-neon-xhigh` for `gemini-4-neon`), never another model. A Claude, Codex or Grok turn without a level must stay without one;
- records the `User-Agent` each stand-in received, and the Claude Code version (`claude-cli/<version>`) the router reports for a client it cannot identify.

The JSON report names each side's failures, the client versions, every client version that changed from control to candidate, and any Antigravity level variant used upstream. It never contains keys.

### Check a proposed model

Add `--model PROVIDER=MODEL_ID[:LEVEL,LEVEL...]` once per proposed model. Without a candidate release, the approved router is the candidate:

```sh
tools/provider-proofs/ai-router-release/check.sh \
  --control-archive "${ARCHIVES:?}/CLIProxyAPI_${CONTROL:?}_linux_amd64.tar.gz" \
  --model "claude=${MODEL:?}:low,medium,high,xhigh,max"
```

When the list also has a new router, pass the three candidate options and `--model` together. Only the candidate side gets the proposed models, so the control keeps proving the harness. Each level adds one turn, and the stand-in must receive that level in the vendor's own field. No file changes.

- **`none`** is a level for Codex and Grok. The router must forward it as `none`, not drop it. The turn without a level is checked separately.
- **Antigravity** takes the ID `agy` lists plus its levels, for example `--model antigravity=gemini-4-neon:low,medium,high,xhigh`. The check sends the base ID with `thinkingLevel`, as `agy` does. The stand-in offers one variant per level, as Google's service does. The router must list the base ID, call the variant of the requested level and forward the level. A variant as the ID is refused.

The check declares the levels to the router, as a catalogue entry would. Router 8.1.36 silently drops the level of a Codex or Grok model that its catalogue does not know. The check cannot prove that the production router's live catalogue has the entry: list that under unproven behavior in the pull request.

| Exit | Meaning |
| --- | --- |
| `0` | Both sides passed every check. |
| `1` | The candidate failed where the control passed. This includes a candidate that exits, rejects its configuration or never serves (`router startup`). The report keeps the control's evidence. This is a finding: diagnose it, or leave the update out. |
| `2` | Setup, a digest mismatch, isolation, or a control failure. A failing control means the harness or a stand-in drifted. Fix that first. A setup failure never approves the candidate. |

The router's Claude upstream uses the Claude Code CLI fingerprint (`fingerprint-profile: claude-code-cli`) that subscription accounts get, so the stand-in sees the same Claude Code version Anthropic would. Antigravity uses a synthetic signed-in credential and `ANTIGRAVITY_MODEL_ENDPOINT_URL` set to its stand-in. If a candidate changes its configuration schema, the control still passes and the candidate fails at startup or listing (exit `1`). Report the schema change and update `router_config` in the same change only when Orbit's production setup changes the same way.

## What it does not prove

- Real vendor accounts, OAuth refresh, quotas, rate limits, cooldown and failover between accounts. These are exercised after the merge, during rollout.
- The Hub relay, the Instance forwarder (`:8319`) and the Management API (`/v8/management`) that the Hub's collector reads. The live proof `proofs/ai-router/provider-rollout.test.ts` covers them against a stub router.
- Real CLI binaries. The check replays each CLI's request shape. The CLI proofs cover the CLIs themselves.

## Approve it

Set `approved.ai-router` `version`, `url` and `sha256` together. Record in the pull request the asset digest from the API and from `checksums.txt`, the check's exit code and report, and the reported Claude Code version for every new Claude model (see [New models](models.md#claude-and-the-ai-router)).
