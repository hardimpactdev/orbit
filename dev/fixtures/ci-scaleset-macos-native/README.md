# Private Native macOS CI Scale Set Proof Fixture (`nick`)

This directory holds a reproducible, secret-free, offline-safe manual GitHub Actions workflow fixture for testing `POST /api/v1/ci/scaleset/macos-native` (`ci:scaleset:macos-native`) on `nick`.

## Why this fixture lives outside `.github/workflows/`

`hardimpactdev/orbit` is a public repository and is permanently forbidden on `nick` (as is the Linux Sabre fixture `hardimpactdev/orbit-ci-sabre-proof-20261215`). Copy `orbit-nick-macos-proof.yml` into a dedicated **private** repository under `hardimpactdev` (for example `hardimpactdev/orbit-ci-nick-proof`) where the existing `orbit-nckrtl` GitHub App (`5011494`, installation `164772419`) has repository access with `administration: write` and `actions: read`.

## What the workflow proves

- Manual `workflow_dispatch` only, with `permissions: {}`.
- Zero secrets, zero `actions/checkout`, zero third-party actions, and zero external network traffic.
- Real Apple Silicon `swiftc -O` and `xcodebuild -version` verification inside each job's isolated `$RUNNER_TEMP`.
- Three jobs (`macos-swift-a`, `macos-swift-b`, `macos-swift-c`) all targeting one unique repository label (`orbit-ci-nick-macos-proof`):
  - `macos-swift-a` and `macos-swift-b` compile and run concurrently on `nick`'s two host-wide slots with a bounded 10-second overlap window.
  - `macos-swift-c` waits for either slot to complete verified Hub + Technician cleanup, then claims and reuses the freed slot.

## 1. Prepare the private repository and record immutable pins

1. Create a private repository under `hardimpactdev` (for example `hardimpactdev/orbit-ci-nick-proof`) and confirm `private == true` and `visibility == "private"`.
2. Grant the existing `orbit-nckrtl` GitHub App installation (`164772419`) access to that private repository (no new permissions or PAT needed; it reuses repository-scoped `administration: write` and `actions: read`).
3. Commit `orbit-nick-macos-proof.yml` at `.github/workflows/orbit-nick-macos-proof.yml` on `refs/heads/main`.
4. Record the repository's immutable numeric `repository_id` and the exact 40-character lowercase `head_sha` of that commit.

## 2. Opt in on the Gateway (`gateway.env`)

Native macOS Scale Set admission is disabled by default. Configure both variables on the Gateway and restart it:

```sh
ORBIT_CI_MACOS_NATIVE_ENABLED=true
ORBIT_CI_MACOS_NATIVE_ALLOWLIST='[
  {
    "organization": "hardimpactdev",
    "organization_id": 217877383,
    "installation_id": 164772419,
    "repository": "hardimpactdev/<private-repo>",
    "repository_id": <positive-numeric-repo-id>,
    "scale_set_name": "orbit-ci-nick-macos-proof",
    "workflow_path": ".github/workflows/orbit-nick-macos-proof.yml",
    "git_ref": "refs/heads/main",
    "head_sha": "<40-char-lowercase-commit-sha>",
    "allowed_actors": ["nckrtl"],
    "allowed_job_names": ["macos-swift-a", "macos-swift-b", "macos-swift-c"]
  }
]'
```

You may add multiple independent private repositories to `ORBIT_CI_MACOS_NATIVE_ALLOWLIST` (each with its own unique `orbit-ci-nick-*` label); the Gateway enforces the host-wide hard cap of 2 concurrent slots on `nick` across all allowlisted repositories.

## 3. Dispatch the manual workflow and start assignments

1. Trigger `Orbit Nick Native macOS Proof` manually via `workflow_dispatch` as `nckrtl` on `refs/heads/main` at the pinned commit SHA.
2. Read the workflow `run_id`, `run_attempt` (`1`), and the three numeric `job_id`s (`JOB_A`, `JOB_B`, `JOB_C`) from GitHub.
3. Submit three independent `POST /api/v1/ci/scaleset/macos-native` requests with distinct `Idempotency-Key` headers:

```sh
BASE="http://${ORBIT_SERVING_ADDRESS}:8080/api/v1"

for pair in "macos-swift-a:${JOB_A}" "macos-swift-b:${JOB_B}" "macos-swift-c:${JOB_C}"; do
  JOB_NAME="${pair%%:*}"
  JOB_ID="${pair##*:}"
  curl -sS -X POST "${BASE}/ci/scaleset/macos-native" \
    -H "Content-Type: application/json" \
    -H "Idempotency-Key: nick-proof-${RUN_ID}-${JOB_NAME}" \
    -d "{
      \"node\": \"nick\",
      \"opt_in\": true,
      \"scale_set_name\": \"orbit-ci-nick-macos-proof\",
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
      \"wait_timeout_seconds\": 180,
      \"job_timeout_seconds\": 300,
      \"teardown_timeout_seconds\": 60
    }"
done
```

4. Poll each returned Operation via `GET /api/v1/operations/<id>` (or cancel any one independently via `POST /api/v1/operations/<id>/cancel` without disturbing its concurrent sibling).
