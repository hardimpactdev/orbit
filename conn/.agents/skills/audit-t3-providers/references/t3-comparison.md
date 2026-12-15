# T3 checkout and offline comparators

Read this guide only when a release changed, a saved comparison is explicitly rerun, or an explicit T3 audit is requested. Do not run T3 checkouts during an ordinary no-change scan.

Paths and commands start in `conn/apps/server/`. Follow [server safety](../../../../apps/server/AGENTS.md) and [Rust build hygiene](../../rust-build-hygiene/SKILL.md) before Cargo. Never create worktrees for upstream T3. For the [saved Claude and Codex comparison](saved-comparison.md), use the exact independent source pins, offline private copies and focused commands there. This includes recovery from a filtered Git checkout without fetching missing objects.

## Prepare upstream T3

**Online staging only.** Choose one command. Even without `--install`, the script fetches `pingdotgg/t3code` `origin/main` and verifies ancestry. Installation runs `vp i --frozen-lockfile`. Record the resolved full SHA before comparing.

```sh
# Historical checkpoint (default — recorded in docs/upkeep.md)
CONN_T3_CHECKOUT="$(tools/t3-checkout.sh --install)" && export CONN_T3_CHECKOUT

# Current upstream main, or a specific full 40-character SHA
CONN_T3_CHECKOUT="$(tools/t3-checkout.sh --rev tip --install)" && export CONN_T3_CHECKOUT
CONN_T3_CHECKOUT="$(tools/t3-checkout.sh --rev "${SHA:?}" --install)" && export CONN_T3_CHECKOUT
```

- Omit `--install` for source-only inspection (`git log`, `git diff`, `tools/sdk-pin.mjs`, model manifest checks).
- When `pnpm_config_store_dir` or `VP_HOME` points to an unwritable path (such as `/srv/orbit-cache/pnpm` on an Instance without that mount), `tools/t3-checkout.sh --install` automatically falls back to a private temp store under `${TMPDIR:-/tmp}`.
- For Claude conformance and probe comparators, install `helpers/sdk-host` once:
  `(cd helpers/sdk-host && npm ci)` (if `NPM_CONFIG_CACHE` is unwritable, override it to a writable temp directory).
- Verify layout and dependencies before running comparators:
  `node tools/t3.mjs`, `node tools/t3.mjs --testkit`, `node tools/t3.mjs --testkit-fixtures`, `node tools/t3.mjs --vp-bin`.
- Remove the disposable `$CONN_T3_CHECKOUT` directory after the comparison.

## Layout and fixture resolution

`tools/t3.mjs` supports both upstream server testkit layouts without blanket fallback:

- **Current layout (since T3 `#55708`):** `apps/server/testkit` and `apps/server/testkit/fixtures`
- **Historical layout (checkpoint `1068d8a6c6` and earlier):** `apps/server/src/orchestration-v2/testkit` and `apps/server/src/orchestration-v2/testkit/fixtures`

If neither layout exists, both exist, a requested fixture file is missing, or `node_modules/vite-plus/bin/vp` is absent, `tools/t3.mjs` exits `2` naming the exact checked paths. Comparators run the installed `node_modules/vite-plus/bin/vp` through Node under sealed environments. Use the loopback namespace in the saved procedure to enforce offline execution.

## Run scoped offline comparators

Compare the same Conn build against both `--rev checkpoint` and the target upstream SHA so pre-existing differences stay separate from new upstream deltas. Never advance the global checkpoint in `docs/upkeep.md` during a scoped comparison.

| Scope | Offline comparator(s) from `conn/apps/server/` |
| --- | --- |
| Codex launch / wire / probe / catalog | `node crates/conn-provider-codex/tools/conformance.mjs [scenario]`, `node crates/conn-provider-codex/tools/probe-conformance/run.mjs`, `node crates/conn-provider-codex/tools/gen-model-catalog.mjs --check` |
| Claude SDK pin / launch / probe / catalog / transcripts | `node tools/sdk-pin.mjs`, `crates/conn-provider-claude/tools/conformance/run.sh [scenario]`, `node crates/conn-provider-claude/tools/probe-conformance/run.mjs`, `crates/conn-provider-claude/tools/gen-catalog/run.sh --check`, `node crates/conn-provider-claude/tools/t3-replay/check.mjs` |
| Antigravity launch / catalog | `node crates/conn-provider-acp/tools/antigravity-conformance.mjs`, `node crates/conn-provider-acp/tools/gen-model-catalog.mjs --check` |
| Grok ACP (historical only) | `node crates/conn-provider-acp/tools/conformance.mjs [scenario]`, `node crates/conn-provider-acp/tools/probe-conformance.mjs` (T3 retired Grok ACP in `#46363`; current T3 exits `2`) |
| Engine replay fixtures | `node crates/conn-engine/tools/t3-fixture-replay/check.mjs --only '<fixture>/<driver>'` |
| Full audit + range report | `tools/audit.sh --from <BASE> --to <TIP>` (with `$CONN_T3_CHECKOUT` at `<TIP>`) |

## Interpret results

For engine replays, omit `--only` for all variants or quote `--only '*/claudeAgent'` for a driver. A single exact selector must report `1 of 1` to pass. Exit 0 means the selected results agree with the expected-failure list. A narrow Claude 401 `INTENTIONAL DIFF` may still print. Record any missing merge-back coverage separately. Selecting an absent merge-back case directly exits 2.

Missing or malformed Vitest results, variant inventory or required 401 comparison evidence, skipped selected tests and unmatched filters are coverage gaps. Inspect the reported work folder privately. A genuine failed assertion stays a failure even if it prevented writing the 401 comparison.

- **Broken setup or unsupported revision (exit `2`, missing fixture/module, vitest boot error):** Report as a setup gap or upstream retirement (for example Grok ACP on current T3). Never mask it by falling back to local fixtures or skipping assertions.
- **Real upstream differences (exit `1` with scenario `DIFF` / `OPEN` frames):** Valid red result. Distinguish differences already present at the checkpoint from new deltas introduced between checkpoint and target. Never suppress differences to make a comparator pass.
