# Codex CLI

Use the `codex` pin in [core.yaml](../../../../../crates/core-yaml/core.yaml) and the existing [shared asset resolver](../../../../../crates/core-yaml/src/bin/nightly/asset.rs). Match the [stable `openai/codex` release](https://api.github.com/repos/openai/codex/releases/latest) tag `rust-v<version>`, exact `codex-package-x86_64-unknown-linux-musl.tar.gz` URL and release asset SHA-256. Check the control against its pin. Keep the whole package, including helper binaries. Verify `codex-package.json` target, version and entrypoint.

In `crates/conn-provider-codex/src/` follow `launch.rs`, `client.rs` and `session.rs`. Set `config.binaryPath` to the staged `bin/codex` and `homePath` to a private Codex home. Check `T3CODE_CODEX_LAUNCH_ARGS` precedence over `launchArgs`. Observe `codex app-server` over stdio through initialize, thread load, turn and completion.

## Run the isolated release proof

From `conn/apps/server/` use [the launcher](../../../../apps/server/tools/upkeep/codex-proof.sh) on a dedicated Linux x86_64 Orbit feature Instance. It needs the Orbit Node runtime, a Linux x86_64 Station binary (static or linked only against standard glibc/libgcc/libm; read-only binaries such as mode `0400` are staged as a private executable copy), GNU tar and noninteractive sudo for private namespaces and a temporary root. Run the launcher as the ordinary user. If isolation fails, stop and report the gap.

Always pass **absolute paths** for `STATE`, `STATION`, cache directories and archives.

- **`--from-state` (exact-URL download on host):** Validates the scanner state checksum, exact pinned `rust-v<version>` GitHub asset URLs and SHA-256 digests, and downloads those exact URLs on the host before entering the offline loopback-only namespace (never querying moving `releases/latest`).
- **`--from-state` + `--cache-dir` (verified offline reuse):** Reuses verified `<version>.tar.gz` archives from `CACHE_DIR` when present and downloads only missing ones from the exact pinned URL.
- **7-argument mode (completely offline):** Uses two pre-downloaded verified archives directly; no downloads occur. `codex-proof.mjs` itself always runs offline inside the loopback-only namespace and never fetches packages.

```bash
# Always use absolute paths for STATE, CACHE_DIR and STATION.
STATE=/abs/path/to/linux-x86_64.json
STATION=/abs/path/to/conn-server

(
  cd /srv/workspace/conn/apps/server
  tools/upkeep/codex-proof.sh --self-test
  tools/upkeep/codex-proof.sh --release-check --from-state "$STATE" "$STATION"
)
```

To run completely offline with already-staged archives, or to run a historical pair when the pin equals the candidate, pass the seven explicit arguments. Modes are default (explicit array, omitted and restored effort on `gpt-6-astra`), `--object-options` (MCP object form), `--catalog` (effective ready catalog, upgrade hint, implicit MCP turn, capability parity and `Persistent`) and `--release-check` (all checks combined).

```bash
(
  set -eu
  umask 077
  STATION=/abs/path/to/conn-server
  cd /srv/workspace/conn/apps/server
  tools/upkeep/codex-proof.sh --self-test
  dir=$(/usr/bin/mktemp -d /tmp/codex-packages.XXXXXXXX)
  trap '/usr/bin/rm -rf -- "$dir"' EXIT
  for v in 0.177.1 0.177.4; do
    /usr/bin/curl -qfsSL --retry 2 --max-time 150 \
      "https://github.com/openai/codex/releases/download/rust-v$v/codex-package-x86_64-unknown-linux-musl.tar.gz" \
      -o "$dir/$v.tar.gz"
  done
  pair=(
    "$STATION"
    0.177.1 adddda54e486a41e38b700771d4bb0da1a1d51cc77a2b57dbd0ebfb08f06abf3 "$dir/0.177.1.tar.gz"
    0.177.4 5723c51c71532ed4b14f842a1378b1662ec893164613f639aa61a6bdb13248e9 "$dir/0.177.4.tar.gz"
  )
  tools/upkeep/codex-proof.sh --release-check "${pair[@]}"
  # Focused legacy modes remain supported:
  tools/upkeep/codex-proof.sh "${pair[@]}"
  tools/upkeep/codex-proof.sh --object-options "${pair[@]}"
  tools/upkeep/codex-proof.sh --catalog "${pair[@]}"
)
```

### Exit codes, invariants vs catalog expectations

Every failure is reported in sanitized form (`<release-or-parity> <scenario> [<kind>] <code>(expected=...,observed=...)`) before temporary scenario directories are cleaned up; no raw vendor/user data, credentials, request bodies or logs are dumped or retained.

- **`exit 0`** — All assertions passed across both releases.
- **`exit 1`** — Both releases completed with verified isolation, archive/binary integrity, mapped `/proc` child identity and clean shutdown, and one or more sanitized mismatches were recorded (including explicit model or effort mismatches). Failure messages distinguish:
  - **`[invariant]` (permanent runtime/protocol truths):** Ready catalog and MCP capability status (`installed`, matching version, non-empty catalog, single `isDefault`, `canRunChildTask`, `canRunCrossProviderChildTask`, zero constraints), explicit option dispatch matching requested model and `reasoning.effort` (array, restored, and MCP object-options forms), implicit HTTP `model` matching `launched.modelSelection.model`, catalog/implicit agreement once aligned, capability parity (no dropped models, efforts, service tiers, or readiness from control to candidate), and `Persistent` protocol contract (`Persistent` capitalized label, `"persistent"` on `thread/start` and `turn/start` `effort` + collaboration settings, and `"disabled"` on loopback `POST /v1/responses`).
  - **`[catalog-expectation]` (current Codex catalog baselines — intentionally sensitive, not permanent truths):** Since `0.177.3`, `gpt-6.3-astra` is expected as T3-preferred default, first model and implicit MCP turn at `low` effort with `Persistent` advertised and no upgrade hint; before `0.177.3`, `updateRequiredModels` is expected to advise `gpt-6.3-astra >= 0.177.3` with `gpt-6-astra/medium` preferred (and `gpt-6.2-sol/low` implicit baseline on `0.177.1`); explicit `gpt-6-astra` is expected to be present with `low`/`medium`/`high` efforts and omitted default `medium`. These checks stay sensitive so intentional upstream catalog shifts surface explicitly as `[catalog-expectation]` exit-1 findings for review rather than passing silently.
- **`exit 2`** — Setup, isolation, archive/package safety or digest integrity, mapped child identity, Station shutdown, duplicate/corrupt run completion, or an incomplete run failed.

### Isolation, integrity and self-test checks

The launcher creates a loopback-only network and a private filesystem with the required binaries, libraries, proof inputs and disposable state. With `--from-state`, it verifies the scanner state checksum, exact pinned `rust-v<version>` GitHub asset URLs and SHA-256 digests on the host before entering the loopback-only namespace; it never queries `releases/latest`. It drops privileges before unpacking inputs and running Node. Each real run checks the mapped `codex app-server` path, version, SHA-256, UID and privilege restrictions during the loopback request and rejects a mismatched child or digest.

The [installer](../../../../../crates/agent/src/executor/roles/runtime/agent_cli.rs) requires a regular manifest and executable regular files at `bin/codex` and `bin/codex-code-mode-host`. The proof rejects all archive links, including internal links, and unsafe paths before extraction. `--self-test` verifies isolation (external canary invisible, `uid=60001`, `no-new-privs`, `setuid(0)` denied, loopback-only network) and rejects:

- Missing or non-executable `bin/codex-code-mode-host`, external symlinks and directory entrypoints.
- Completions for another run ID and duplicate terminal outcomes, including failed then completed, for both the provider turn and run.
- Seeded wrong child path or SHA-256 (`exit 2` class) vs explicit model/effort mismatches (`exit 1` class, sanitized, including wrong explicit model and wrong omitted default effort).
- Seeded `[catalog-expectation]` vs `[invariant]` failures across defaults, missing models, lingering upgrade hints, implicit-vs-catalog drift, bad `Persistent` labels and dropped candidate capabilities (models, reasoning efforts, service tiers or readiness); candidate never auto-accepts a reduced baseline.
- Seeded `Persistent` mismatches at the app-server request boundary (`thread/start` `config.model_reasoning_effort`, `turn/start` `effort`, `turn/start` `collaborationMode.settings.reasoning_effort`) and on the loopback Responses request (`reasoning.effort` != `disabled`).
- Tampered scanner state checksums, moving `releases/latest` URLs and non-advancing versions.

### What `--catalog` and `--release-check` verify

- **Effective ready catalog:** Probes the staged package (`CONN_CODEX_STATUS_PROBE=on`), calls `server.refreshProviders`, `server.getConfig` and MCP `orchestrator_capabilities`, and checks ready status, version, models, upgrade hints (`updateRequiredModels`) and capability non-regression from control to candidate.
- **T3-preferred default vs implicit MCP turn:** Distinguishes the catalog `isDefault` entry from an implicit `conn_thread_launch` (no `modelSelection`, which Station resolves from `models[0]`), verifying the actual model and `reasoning.effort` observed on loopback `POST /v1/responses`.
- **Version boundary (`0.177.3`) catalog expectations:** Releases before `0.177.3` are expected to surface `updateRequiredModels` for `gpt-6.3-astra >= 0.177.3` and prefer `gpt-6-astra` (`medium`). Releases at or after `0.177.3` are expected to offer `gpt-6.3-astra` as T3-preferred default with `low` default effort, `Persistent` label, no upgrade hint, and catalog default agreeing with the implicit MCP turn.
- **Persistent effort:** Where advertised (expected at or after `0.177.3`), validates `persistent` at the `codex app-server` JSON-RPC request boundary through a transparent stdio tap while checking the real mapped `codex` binary identity, and verifies Codex's `reasoning.effort: "disabled"` mapping on loopback `POST /v1/responses` with a single completed turn and run.
- **Explicit options:** `--release-check` also runs the array (`selected`, `omitted` catalog-expectation check for `medium`, `restored`) and MCP object (`object-options`) high-effort checks on `gpt-6-astra`.

### Observed baselines (2026-12-14, Codex 0.177.1 vs 0.177.4)

- **Station 0.7.3 (`/opt/conn-server/0.7.3/conn-server`):** Both releases passed the default array/omitted/restored proof (`gpt-6-astra` high, medium, high; exit 0). Both failed `--object-options` by sending `medium` for `{ "reasoningEffort": "high" }` (exit 1, two `[invariant]` mismatches). `--release-check` exited 1 with `[catalog-expectation]` and `[invariant]` mismatches: missing `0.177.3` upgrade hint on `0.177.1`, `0.177.4` preferring `gpt-6-astra/medium` instead of `gpt-6.3-astra/low`, uncapitalized `persistent` label (`[invariant]`), catalog-vs-implicit disagreement on `0.177.4` (`[invariant]`), and both `object-options` failures (`[invariant]`).
- **Station 0.7.5 (branch `station-provider-maintenance` at `6094678b`, binary SHA-256 `06439c74a0cde72beccc69feb88c440b5436742d67fcdb0f0cbe4d429e38f455`):** `--release-check` passed (exit 0) for `0.177.1` vs `0.177.4`:
  - `0.177.1`: ready (`11` models), `upgrade-hint=gpt-6.3-astra>=0.177.3`, T3-preferred default `gpt-6-astra/medium`, first model and implicit MCP turn `gpt-6.2-sol/low` (preexisting discrepancy exposed explicitly), `persistent` not advertised, explicit array/omitted/restored and object options passed.
  - `0.177.4`: ready (`12` models), no upgrade hint, T3-preferred default and implicit MCP turn agreed on `gpt-6.3-astra/low`, `gpt-6.3-astra` advertised `Persistent`, capability parity passed (`added-models=gpt-6.3-astra`, `dropped=none`), `Persistent` verified `"persistent"` at `thread/start` and `turn/start` (`effort` + collaboration settings) and `"disabled"` on loopback `POST /v1/responses`, explicit array/omitted/restored and object options passed.
  - Each turn made one synthetic request, verified the mapped `codex` binary and privileges, returned one assistant answer and recorded exactly one terminal provider turn and one terminal run for the launched run ID, both completed. Exit 2 means setup or another check prevented a complete comparison.

## Extend coverage when needed

- Require explicit `reasoningEffort` through thread start, resume and fork (`config.model_reasoning_effort`), `turn/start` (`effort` and collaboration settings), then `reasoning.effort` in the loopback `POST /v1/responses`. Check the actual model, assistant text and one terminal provider turn and run.
- The isolated script proves fresh threads against a synthetic loopback Responses server. Cover resume and fork separately, and replay interruption, approval denial, compaction and context restoration across `0.171` when affected. Live service behavior requires separately authorized testing.

From `conn/apps/server/` run the native checks first. The last two commands compare T3 stubs with a prepared checkout.

```sh
cargo test --locked -p conn-provider-codex replay_tests
cargo test --locked -p conn-provider-codex threads_and_turns_run_at_the_selected_or_catalog_default_effort
cargo test --locked -p conn-provider-codex a_fork_sends_its_own_model_and_cwd
node crates/conn-provider-codex/tools/conformance.mjs
node crates/conn-provider-codex/tools/probe-conformance/run.mjs
```
