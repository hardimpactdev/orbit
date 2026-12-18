# Repeat the saved Claude and Codex comparison

**Historical baseline (2026-12-14, Instance 175).** The pins, SHAs and results below describe that comparison, not the current pins. Use this recipe only for an explicitly requested repeat of the Linux x86_64 comparison. It needs no new scan. Keep the saved observations and the global checkpoint unchanged. Record the Conn revision you actually test. The native tests and examples use that source, while the separate package proofs use the supplied Station executable.

## Start a private session

Run the selected blocks in one fresh Bash shell from `conn/apps/server/`. Use an ordinary user on a dedicated Linux feature Instance with Orbit Node 24, Git with `GIT_NO_LAZY_FETCH` support and local history through `3fbc89be^`, GNU tools, Python 3.11+, noninteractive sudo for namespaces, the pinned Rust toolchain and a populated Cargo cache for the server lockfile. Follow [build hygiene](../../../../conn/.agents/skills/rust-build-hygiene/SKILL.md) before Cargo. Set `PRIVATE_ROOT` to an absolute, private, disk-backed directory outside the checkout with room for three installed trees and a build. Check inodes too. Set `JOBS` within the host's available build capacity.

```bash
set -euo pipefail
umask 077
export GIT_NO_LAZY_FETCH=1 GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
D=$(mktemp -d "${PRIVATE_ROOT:?}/provider-repeat.XXXXXXXX")
mkdir "$D/home" "$D/tmp"
BASE=1068d8a6c6902353630c825fb45878b9c0ac43f1
CL=67cbebd6bbc3713fe48a4263532a1aeb3a53895c
CX=318b6bcd5274b74baa2c5803e60539405dd0f87c
skill=../../../.agents/skills/audit-ai-cli-providers
git rev-parse HEAD
git status --short --branch
git show 3fbc89be^:crates/core-yaml/core.yaml | sed -n '/^  claude-code:/,/^  incus:/p'
sed -n '/^  claude-code:/,/^  incus:/p' ../../../crates/core-yaml/core.yaml
sha256sum Cargo.lock docs/upkeep.md helpers/sdk-host/package{,-lock}.json
df -h "$D"
df -i "$D"
ps -C cargo,rustc -o comm= || true

offline() {
  nice -n 15 sudo -n /usr/bin/unshare --net --pid --fork --mount-proc --kill-child --ipc \
    /bin/bash -ec '
      /usr/bin/ip link set lo up
      exec /usr/bin/setpriv --reuid="$2" --regid="$3" --clear-groups --no-new-privs \
        --bounding-set=-all --inh-caps=-all --ambient-caps=-all /usr/bin/env -i \
        HOME="$1/home" TMPDIR="$1/tmp" USER="$4" LANG=C.UTF-8 \
        PATH="$5/bin:/opt/orbit-runtime/bin:/usr/bin:/bin" \
        CARGO_HOME="$5" RUSTUP_HOME="$6" RUSTUP_AUTO_INSTALL=0 \
        CARGO_BUILD_JOBS="$7" CARGO_INCREMENTAL=0 CARGO_NET_OFFLINE=true \
        CARGO_TARGET_DIR="$1/target" GIT_CONFIG_GLOBAL=/dev/null \
        GIT_CONFIG_NOSYSTEM=1 GIT_NO_LAZY_FETCH=1 "${@:8}"
    ' _ "$D" "$(id -u)" "$(id -g)" "$(id -un)" \
    "${CARGO_HOME:-$HOME/.cargo}" "${RUSTUP_HOME:-$HOME/.rustup}" "${JOBS:?}" "$@"
}
offline node --test tools/t3.test.mjs crates/conn-provider-codex/tools/conformance.test.mjs \
  crates/conn-engine/tools/t3-fixture-replay/*.test.mjs
offline cargo test --locked -p conn-provider-codex replay_tests
offline cargo test --locked -p conn-provider-claude replay_tests
offline cargo test --locked -p conn-provider-codex threads_and_turns_run_at_the_selected_or_catalog_default_effort
offline cargo test --locked -p conn-provider-codex a_fork_sends_its_own_model_and_cwd
```

Require nonzero test counts. Stop on missing dependencies or isolation failures. Never retry outside the namespace. The engine fixtures and SDK lock check need no local `npm ci`.

### Identify the package inputs separately

The saved CLI controls match the pins before `3fbc89be`. The current CLI pins already equal both saved candidates. The SDK lock still selects the control.

| Input | Saved control | Saved candidate | Integrity in the saved observation |
| --- | --- | --- | --- |
| Codex Linux musl package | 0.177.1 | 0.177.4 | Both SHA-256 |
| Claude Code Linux x64 glibc | 2.1.337 | 2.1.346 | Prior pin SHA-256 only, candidate npm SHA-512 |
| Claude Agent SDK | 0.3.321 | 0.3.346 | Both npm SHA-512 |

For a package repeat, supply the absolute path of a trusted Linux x86_64 `STATION` binary and record its SHA-256. If using a saved scanner file, set `STATE` to its absolute path. These read-only commands validate the observation checksum and exact URLs. Compare the output with the guide's versions and digests before running a proof. A later observation may describe another pair. Never rewrite it to fit this comparison.

```bash
sha256sum "${STATE:?}" "${STATION:?}"
offline node tools/upkeep/codex-proof.mjs --read-state "$STATE"
offline node tools/upkeep/claude-proof.mjs --parse-observations --state "$STATE"
```

The [Codex](codex.md) and [Claude](claude.md) guides give the offline launcher commands for pre-staged archives without `STATE`. Their `--from-state` commands can download packages on the host. Run the launchers as the ordinary user outside `offline`, since each sets up its own sandbox. No package or scanner file is required for the following T3 checks.

## Prepare independent T3 revisions

Use **one** of the following sources. The kit writes temporary tests, so every run needs its own writable copy, including installed workspace dependencies. Use standalone, trusted checkouts of `pingdotgg/t3code` with a fetched `origin/main`, no shared Git object store, external dependency links, local changes or extra tests. Never use a shared working tree, Git worktree or hard-link copy.

**Offline with prepared trees.** Set `BASE_TREE`, `CODEX_TREE` and `CLAUDE_TREE` to absolute paths at the three exact SHAs. Copy without dereferencing workspace links.

```bash
offline cp -a --reflink=auto "${BASE_TREE:?}" "$D/base"
offline cp -a --reflink=auto "${CODEX_TREE:?}" "$D/tip"
offline cp -a --reflink=auto "${CLAUDE_TREE:?}" "$D/claude"
```

**Offline with a filtered Codex tree.** If the separate Claude tree is unavailable, copy only the first two trees above. Supply `CL_ARCHIVE`, the local unmodified GitHub source archive for `$CL`. Alternatively use a trusted read-only cache with `base.tar.gz` and `tip.tar.gz` containing those two directory names (including `.git` and installed dependencies), `$CL.tar.gz` and `SHA256SUMS`. Only use archives from a trusted preparer. Set `CACHE` to its absolute path and `MANIFEST_SHA256` to the independently recorded digest. This block replaces the tree copies.

```bash
(
  cd "${CACHE:?}"
  printf '%s  SHA256SUMS\n' "${MANIFEST_SHA256:?}" | sha256sum -c -
  sha256sum -c SHA256SUMS
)
offline tar -xzf "$CACHE/base.tar.gz" -C "$D"
offline tar -xzf "$CACHE/tip.tar.gz" -C "$D"
CL_ARCHIVE="$CACHE/$CL.tar.gz"
```

For either filtered input, run the [offline preparation helper](../scripts/prepare-claude.py) once. It checks the source HEAD, target ancestry, package manifests, workspace file and lockfile before reusing dependencies in a new copy. It requires the archive SHA-256 `3815880e77b941ac737161e1f50dd1d903ec6b6813b53bba050d469b73109b6d`. It reads only regular entries at the target tree's missing paths, compares each `git hash-object` result to the tree's blob ID before writing, then checks out the detached target. The original filtered input lacked 11 blobs. A missing commit, tree, mismatched digest or dependency change stops preparation. Discard the incomplete copy.

```bash
offline CONN_T3_CHECKOUT="$D/tip" node tools/t3.mjs
offline python3 "$skill/scripts/prepare-claude.py" "$D/tip" "${CL_ARCHIVE:?}" "$D/claude"
```

**Separate online staging only.** If downloads are authorized, [prepare three installed checkouts](t3-comparison.md#prepare-upstream-t3) with `tools/t3-checkout.sh --rev "$BASE" --install`, `--rev "$CX"` and `--rev "$CL"`, each with `--install`. The script fetches main even for a pinned SHA. For the filtered route the exact source URL is `https://codeload.github.com/pingdotgg/t3code/tar.gz/67cbebd6bbc3713fe48a4263532a1aeb3a53895c`. Stage it separately and keep the digest check. No command in the offline procedure fetches missing data.

## Verify and replay

Check the exact HEAD **and** ancestry for each tree. The layout checks also verify the official origin and clean tracked files. Use the same example per comparator across both revisions. Copy each binary before another build can reuse the example name.

```bash
upstream() { offline CONN_T3_CHECKOUT="$tree" CONN_CHECK_BINARIES="$D/bin" "$@"; }
verify_tree() {
  local tree=$1
  test "$(offline git -C "$tree" rev-parse HEAD)" = "$2"
  offline git -C "$tree" merge-base --is-ancestor HEAD origin/main
  offline git -C "$tree" merge-base --is-ancestor "$BASE" HEAD
  offline git -C "$tree" diff --exit-code HEAD --
  upstream node tools/t3.mjs
  upstream node tools/t3.mjs --testkit
  upstream node tools/t3.mjs --testkit-fixtures
  upstream node tools/t3.mjs --vp-bin
}
verify_tree "$D/base" "$BASE"
verify_tree "$D/claude" "$CL"
verify_tree "$D/tip" "$CX"
df -h "$D/target"
ps -C cargo,rustc -o comm= || true
for pair in conn-server/t3_fixture_replay conn-provider-codex/conformance; do
  binary=$(offline node tools/check-binaries.mjs "${pair%/*}" "${pair#*/}")
  install -Dm700 "$binary" "$D/bin/$pair"
  sha256sum "$D/bin/$pair"
done

engine=crates/conn-engine/tools/t3-fixture-replay/check.mjs
codex=crates/conn-provider-codex/tools/conformance.mjs
for tree in "$D/base" "$D/claude"; do
  upstream node tools/sdk-pin.mjs
  for selector in \
    claude_result_is_error/claudeAgent \
    usage_limit/claudeAgent \
    claude_auto_mode_unavailable/claudeAgent \
    claude_background_wake_before_queued_prompt_no_echo/claudeAgent
  do
    echo "$tree $selector"
    upstream node "$engine" --keep --only "$selector"
  done
done
```

Expect SDK `0.3.321` twice and **1 of 1** for each case-sensitive selector. The historical 401 guidance agrees exactly. The target prints `INTENTIONAL DIFF` on exit 0 only for the exact extra T3 settings-login instruction. Orbit owns provider accounts. Require the default credential path, complete matching SDK frames, a failed first run classified as `api_error_401`, exact Station CLI login and API-key guidance, and the full upstream assertion including recovery on a copy.

### Check what actually ran

Count only the requested results. Unselected fixture callbacks return immediately and still appear in Vitest totals. At `$BASE`, the imported `ThreadMergeBack.integration.test.ts` runs outside the `--only` filter. Both `thread_merge_back_siblings/codex` and `thread_merge_back_siblings/claudeAgent` write plans and results even for an unmatched selector. Expect three driver results per positive run and two per unmatched run. At `$CL`, report the warning that both siblings are absent. Expect one result per positive run and zero per unmatched run.

`--keep` prints a private work folder even on success. Find the exact selector in `variants.json` and its single passed assertion in `report.json`. Check its own `plan.json` and `result.json` in the matching scenario directory. Require `host-result.json` to show completion without a mismatch and a cursor equal to both the total and the line count of `transcript.ndjson`. For the 401 case compare `actual` and `expected` in the work folder's `claude-401.json`. Keep raw captures private.

Run these controls separately. Require exit 2 **and** the expected diagnostic so an unrelated setup failure cannot pass. Count no coverage for these calls.

```bash
expect_gap() {
  local diagnostic=$1 output status=0
  shift
  output=$(upstream node "$@" 2>&1) || status=$?
  printf '%s\nexit=%s\n' "$output" "$status"
  [[ $status == 2 && $output == *"$diagnostic"* ]]
}
for tree in "$D/base" "$D/claude"; do
  for selector in usage_limit/claudeagent missing_baseline_case/claudeAgent; do
    expect_gap "no fixture variants match --only $selector" "$engine" --keep --only "$selector"
  done
done
tree="$D/claude"
for driver in codex claudeAgent; do
  expect_gap "no ThreadMergeBack.integration.test.ts" "$engine" --only "thread_merge_back_siblings/$driver"
done
tree="$D/tip"
expect_gap "duplicate scenario selection" "$codex" mcp mcp
expect_gap "unknown scenario Device" "$codex" mcp Device
```

### Compare Codex captures

Run both Codex scenarios **together** twice per revision. Keep both exit codes and record the first open field. The block returns 1 if either revision has an open difference.

```bash
comparison_status=0
for tree in "$D/base" "$D/tip"; do
  for attempt in 1 2; do
    status=0
    upstream node "$codex" --keep mcp device || status=$?
    echo "$tree mcp device attempt=$attempt exit=$status"
    case "$status" in
      0) ;;
      1) comparison_status=1 ;;
      *) exit "$status" ;;
    esac
  done
done
sha256sum docs/upkeep.md "$D/bin/"*/*
(exit "$comparison_status")
```

In each work folder, check both `mcp/` and `device/`. Inspect `ts/stub.ndjson` and `rust/stub.ndjson` for ordered frames and one successful runtime exit per process. Confirm one completed turn per side in `ts/calls.json` and `rust/events.json`.

Distinguish named `RAW` differences from `OPEN`. Check the [reviewed Codex MCP and device differences](../../../../conn/apps/server/crates/conn-provider-codex/README.md#codex-mcp-and-device-comparison) for the Conn revision under test. Report both runs, including intermittent failures. Exit 1 with complete evidence is a real finding, even at the checkpoint. Exit 2 means missing coverage. Neither result alone attributes a change to vendor packages. Save sanitized findings, verify the checkpoint hash stayed unchanged, then remove only your private `$D` with `rm -rf -- "${D:?}"`.
