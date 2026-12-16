# Private Native macOS CI Scale Set Proof Fixture (`nick`)

This directory holds a reproducible, secret-free, offline-safe manual GitHub Actions workflow fixture for testing `POST /api/v1/ci/scaleset/macos-native` (`ci:scaleset:macos-native`) on `nick`.

## Trust boundary & security invariants

- **Shared `ci-runner` (UID 503) trust boundary:** Both host-wide slots on `nick` execute bare-host under the same unprivileged macOS user (`ci-runner`, UID 503). Per-job directories provide hygiene and collision avoidance only, not OS isolation. **All writers to every allowlisted private repository must be mutually trusted.** Never allowlist a public repository, a fork, or any private repository with untrusted collaborators.
- **Why this fixture lives outside `.github/workflows/`:** `hardimpactdev/orbit` is a public repository and is permanently forbidden on `nick` (as is the Linux Sabre fixture `hardimpactdev/orbit-ci-sabre-proof-20261215`). Copy `orbit-nick-macos-proof.yml` into a dedicated **private** non-fork repository under `hardimpactdev` (for example `hardimpactdev/orbit-ci-nick-proof`) where the existing `orbit-nckrtl` GitHub App (`5011494`, installation `164772419`) has repository access with `administration: write` and `actions: read`.
- **Single-job Scale Set per distinct label:** Real GitHub Actions JIT configurations bind to a Scale Set rather than a specific `runnerRequestId`, so concurrent jobs sharing one Scale Set could swap runners. Each allowlist entry therefore pins **one globally unique `orbit-ci-nick-*` label to one exact `job_name`** on a private repository. Multiple entries may target the same private repository when each entry has its own distinct label (`-a`, `-b`, `-c`).

## What the workflow proves

- Manual `workflow_dispatch` only, with `permissions: {}`.
- Zero secrets, zero `actions/checkout`, zero third-party actions, and zero external network traffic.
- Real Apple Silicon `swiftc -O` and `xcodebuild -version` verification inside each job's isolated `$RUNNER_TEMP`.
- Three jobs (`macos-swift-a`, `macos-swift-b`, `macos-swift-c`) targeting three distinct labels (`orbit-ci-nick-macos-proof-a`, `orbit-ci-nick-macos-proof-b`, `orbit-ci-nick-macos-proof-c`):
  - `macos-swift-a` and `macos-swift-b` compile and run concurrently on `nick`'s two host-wide slots with a bounded 45-second default overlap window (configurable up to 120 seconds) so both overlap demonstrably on real GitHub queue timing.
  - `macos-swift-c` waits in strict host-wide FIFO order while both slots are busy, then claims and reuses the first slot that completes verified Hub + Technician cleanup.
  - Even though all three jobs share one GitHub `workflow_run_id`, the Gateway generates a distinct internal `run_id` (`nick-<12hex>`) and distinct `order_id` per Operation so Technician at-most-once run deduplication never suppresses sibling jobs.

## 1. Prepare the private repository and record immutable pins

1. Create a private non-fork repository under `hardimpactdev` (for example `hardimpactdev/orbit-ci-nick-proof`) and confirm `private == true`, `visibility == "private"`, and `fork == false`.
2. Grant the existing `orbit-nckrtl` GitHub App installation (`164772419`) access to that private repository (no new permissions or PAT needed; it reuses repository-scoped `administration: write` and `actions: read`).
3. Commit `orbit-nick-macos-proof.yml` at `.github/workflows/orbit-nick-macos-proof.yml` on `refs/heads/main`.
4. Record the repository's immutable numeric `repository_id` and the exact 40-character lowercase `head_sha` of that commit.

## 2. Opt in on the Gateway (`gateway.env`)

Native macOS Scale Set admission is disabled by default. Configure both variables on the Gateway and restart it (note one entry per unique `scale_set_name` + exact `job_name`):

```sh
ORBIT_CI_MACOS_NATIVE_ENABLED=true
ORBIT_CI_MACOS_NATIVE_ALLOWLIST='[
  {
    "organization": "hardimpactdev",
    "organization_id": 217877383,
    "installation_id": 164772419,
    "repository": "hardimpactdev/<private-repo>",
    "repository_id": <positive-numeric-repo-id>,
    "scale_set_name": "orbit-ci-nick-macos-proof-a",
    "workflow_path": ".github/workflows/orbit-nick-macos-proof.yml",
    "git_ref": "refs/heads/main",
    "head_sha": "<40-char-lowercase-commit-sha>",
    "allowed_actors": ["nckrtl"],
    "job_name": "macos-swift-a"
  },
  {
    "organization": "hardimpactdev",
    "organization_id": 217877383,
    "installation_id": 164772419,
    "repository": "hardimpactdev/<private-repo>",
    "repository_id": <positive-numeric-repo-id>,
    "scale_set_name": "orbit-ci-nick-macos-proof-b",
    "workflow_path": ".github/workflows/orbit-nick-macos-proof.yml",
    "git_ref": "refs/heads/main",
    "head_sha": "<40-char-lowercase-commit-sha>",
    "allowed_actors": ["nckrtl"],
    "job_name": "macos-swift-b"
  },
  {
    "organization": "hardimpactdev",
    "organization_id": 217877383,
    "installation_id": 164772419,
    "repository": "hardimpactdev/<private-repo>",
    "repository_id": <positive-numeric-repo-id>,
    "scale_set_name": "orbit-ci-nick-macos-proof-c",
    "workflow_path": ".github/workflows/orbit-nick-macos-proof.yml",
    "git_ref": "refs/heads/main",
    "head_sha": "<40-char-lowercase-commit-sha>",
    "allowed_actors": ["nckrtl"],
    "job_name": "macos-swift-c"
  }
]'
```

You may add multiple independent private repositories (and multiple distinct labels per repository) to `ORBIT_CI_MACOS_NATIVE_ALLOWLIST`; the Gateway enforces per-label exclusivity (`409 ci.scaleset_busy` on live same-label collisions) and the host-wide hard cap of 2 concurrent slots on `nick` across all allowlisted repositories.

## 3. Clean stale workflow runs prior to retry

Before dispatching a fresh proof run (especially after a cancelled or failed attempt), **cancel any stale `queued` or `in_progress` workflow runs** in the private repository targeting `orbit-ci-nick-macos-proof-{a,b,c}`. Because the Gateway fails closed on stale or unexpected jobs (`scaleset.correlation_mismatch` / `scaleset.unexpected_job`), an older queued job on the same label will cause the new single-job Scale Set to refuse admission without minting a JIT config.

## 4. Dispatch the manual workflow and start assignments

1. Trigger `Orbit Nick Native macOS Proof` manually via `workflow_dispatch` as `nckrtl` on `refs/heads/main` at the pinned commit SHA (with `overlap_seconds: "45"`, or higher up to `"120"` if you want a wider overlap margin).
2. Read the workflow `run_id`, `run_attempt` (`1`), and the three numeric `job_id`s (`JOB_A`, `JOB_B`, `JOB_C`) from GitHub.
3. Submit three independent `POST /api/v1/ci/scaleset/macos-native` requests with distinct `Idempotency-Key` headers and each job's matching `scale_set_name`:

```sh
BASE="http://${ORBIT_SERVING_ADDRESS}:8080/api/v1"

for triple in \
  "orbit-ci-nick-macos-proof-a:macos-swift-a:${JOB_A}" \
  "orbit-ci-nick-macos-proof-b:macos-swift-b:${JOB_B}" \
  "orbit-ci-nick-macos-proof-c:macos-swift-c:${JOB_C}"; do
  IFS=: read -r LABEL JOB_NAME JOB_ID <<<"${triple}"
  curl -sS -X POST "${BASE}/ci/scaleset/macos-native" \
    -H "Content-Type: application/json" \
    -H "Idempotency-Key: nick-proof-${RUN_ID}-${JOB_NAME}" \
    -d "{
      \"node\": \"nick\",
      \"opt_in\": true,
      \"scale_set_name\": \"${LABEL}\",
      \"organization\": \"hardimpactdev\",
      \"installation_id\": 164772419,
      \"repository\": \"hardimpactdev/<private-repo>\",
      \"repository_id\": <positive-numeric-repo-id>,
      \"workflow_path\": \".github/workflows/orbit-nick-macos-proof.yml\",
      \"git_ref\": \"refs/heads/main\",
      \"head_sha\": \"<40-char-lowercase-commit-sha>\",
      \"run_id\": ${RUN_ID},
      \"run_attempt\": 1,
      \"job_name\": \"${JOB_NAME}\",
      \"job_id\": ${JOB_ID},
      \"wait_timeout_seconds\": 240,
      \"job_timeout_seconds\": 300,
      \"teardown_timeout_seconds\": 60
    }"
done
```

4. Poll each returned Operation via `GET /api/v1/operations/<id>` (or cancel any one independently via `POST /api/v1/operations/<id>/cancel` without disturbing its concurrent sibling).

## 5. Verified quarantine recovery

If an assignment is quarantined because either Technician cleanup or Hub GitHub cleanup could not be verified (for example, a Gateway restart mid-run, a lost NATS reply, a timed-out order, or a runner that GitHub still reported busy/online during teardown), its host slot and label stay durably blocked across restarts (`409 ci.scaleset_quarantined`).

The Gateway runs one unified verified reconciliation engine automatically on **Gateway startup** and **pre-admission** (whenever quarantine would block a slot or target label):

1. **Technician verification:** queries `nick` via `CancelOrder` (`Fenced` proves no worker was created; `Finished` recalls the authoritative journaled receipt via an expired empty-params probe and requires `cleanup_verified == true` matching `(run_id, runner_name)`; `Signaled` waits boundedly for a verified receipt; `Recovering` or an offline node stays quarantined).
   On an idle order, the Technician retries that order's quarantined slot even if both Hub slots are blocked. Startup and late cleanup persist verified absence against the order, run, runner and local slot before releasing the slot. The Technician adds this proof to the interrupted or failed journal answer without replaying the job or changing its failure. Missing or conflicting records cannot establish cleanup. The offline [receipt fixture](recovered-interruption.json) connects the Technician restart test to the Hub admission test.
2. **Hub verification:** checks owned GitHub runner and Scale Set ownership, **never deletes a busy/online runner**, removes only verified idle owned resources, and confirms read-back absence.
3. **Clear condition:** quarantine clears and releases the slot/label ONLY when BOTH Technician and Hub cleanup positively verify. Once any live job exits and Technician cleanup settles, either restarting the Gateway or submitting the next assignment automatically reconciles and clears the quarantine with zero manual SQL edits.
