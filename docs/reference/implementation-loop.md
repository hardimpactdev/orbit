---
title: "Feature delivery"
description: "How a change reaches main: review evidence, CI, local checks, worktrees, and the merge queue."
covers:
  - apps/docs/app/{Documentation/{AdrLifecycle,DocsImpact}.php,Librarian/**}
  - bin/{review-check,task-check,test,ci-build-plan,ci-units,ci-delivery,ci-queue,ci-tree-receipt,ci-proof-eligibility,ci-proof-run,ci-proof-manual,ci-cache-ref,ci-runner-prerequisites,check-processes,php-build,swamp-shape-gate}
  - "{swamp/bin/{check-grant-patterns,validate-swamp-workflows,check-swamp-base-policy,swamp-shape-python,swamp_shape_host_tools}.py,swamp/bin/{check-swamp-shape,gate-test-support}.ts,swamp/config/swamp-shape-baseline.json,tools/check-processes.php}"
  - "{tools/check_budget.py,tools/pest_runtime.py,bin/pest-plain,swamp/tests/_support/slice.ts}"
  - "{apps/*,packages/php-sdk}/rector.php"
  - tools/{phpstan/**,ci-runners/{setup.sh,javascript.py,user-manager.sh},agent_command.py}
  - .github/{ci/**,workflows/*.yml,actions/{agent-cargo-cache,php}/action.yml}
  - apps/gateway/{phpunit.xml,database/migrations/2026_12_04_000000_seed_schema_baseline_reference_rows.php,tests/Support/TestDatabaseEnvironment.php,tests/Support/TestDatabaseGuard.php}
---

# Feature delivery

A feature reaches `main` as one complete pull request with code, tests, documentation, and any in-progress ADRs ([Contributor guide](/contributor-guide)). This page documents review evidence, CI jobs, budgets, local gates, and the merge queue ([stage 4](/reference/command-development-pipeline#4-pr-and-ci)).

## Review on Incus

Orbit's independent reviewer checks the complete PR and reproduces fleet behavior in a [task copy's nested fleet](/reference/tasks#build-a-feature-in-one-copy) before merge. The review records enough sanitized evidence for another maintainer to assess the result:

| Evidence | Content |
| --- | --- |
| Revision | Exact PR head and source revision run on the nested fleet |
| Environment | Node roles, OS, configuration, and resource identity |
| Acceptance | Actions, expected vs observed outcomes, exit codes, and state changes |
| CI | Passing `Required checks` for the reviewed head |
| Limitations | Unverified behavior, failed checks, and open findings |
| Verdict | Whether the feature is ready for maintainer approval |

Address every blocking finding and repeat affected checks before merging.

## CI

`.github/workflows/ci.yml` uses `.github/ci/checks.toml` and `bin/ci-build-plan` to select only the jobs whose inputs changed, then aggregates them in `Required checks`.

| Job | What it runs |
| --- | --- |
| `gateway-static` | `composer analyse`, `pest --list-tests`, and the real-kernel nftables tests of the model forwarder and the Instance egress proxy (2 min timeout; restores the Gateway vendor cache and saves none) |
| `gateway-tests` | Gateway static checks and 5 Pest shards (`vendor/bin/pest --parallel --shard=N/5`, timed by `apps/gateway/tests/.pest/shards.json`) |
| `gateway-real-clients` | Gateway tests requiring real MySQL/PostgreSQL clients (`ORBIT_REAL_DATABASE_CLIENTS=1`) |
| `cli-tests` | CLI static checks and Pest suite |
| `sdk-tests` | PHP SDK static checks and Pest suite |
| `docs` | Generated contracts (`bin/build-api`, web API types), `composer docs-build`, `composer docs-lint`, `bin/docs-impact --gate` and the CLI dev dependencies for the contract replay (PRs and `merge_group`), Docs Pest suite, `bin/check-executor-actions`, and `bin/check-flows` (3 min timeout) |
| `web` | `bun run check`, `bun run test:unit`, `bun run test:browser`, and `bun run build` (PRs and `merge_group`) |
| `agent` | `cargo check --locked --all-targets` and `cargo clippy --locked --workspace --all-targets -- -D warnings` run in parallel with `scripts/check-crates test --locked` for the agent and its composed extensions. Each job has a four-minute limit, and both gate `Required checks`. |
| `swamp` | Swamp control checks, workflow validation, and Deno operation tests |
| `proof-run` | Selected command proofs when `ORBIT_PROOF_ENABLED=true` |
| `ci-policy` | Runner policy, workflow hygiene, and `checks.toml` checks (6 min timeout) |

Pull requests and merge queue runs read the caches that `main` saved. `main` runs no tests, so three jobs there save those caches and gate nothing: `gateway-test-caches`, `web-test-caches`, and `agent-test-caches`. Both Rust jobs only restore the Cargo cache, which holds the registry, Git dependencies, and compiled dependencies in `apps/agent/target`. The warm job on `main` clears workspace build outputs before saving because fresh checkouts rebuild them. After a lockfile change the Rust jobs start from the newest entry built by the same compiler on the same operating system and architecture, and Cargo rebuilds what changed.

The agent jobs, the agent release builds and the development containers build with one Rust version, the pin of the shared runtime folder, which the cache action and the release workflow read with `bin/rust-pin rust` ([The Rust toolchain](/reference/development-containers#the-rust-toolchain)). The CI policy tests fail when a CI file selects another, and a change of the recipe, `bin/rust-pin` or its reader selects the agent jobs.

Local `bin/ci-units run` timing files (`ci-unit-times.json`) are ignored by Git and rejected by `Required checks` if force-added.

### One PHP build in CI

`.github/actions/php/action.yml` installs PHP 8.5 (`coverage: none`, no TIA) and Composer 2.10.3. Web jobs use Bun 1.4.2 and `.node-version`. Static PHP binary compilation (`bin/php-build`) validates pins on PRs and builds/publishes only on `main`.

The Docs job removes `GITHUB_TOKEN`, `GH_TOKEN` and `COMPOSER_AUTH` before the impact gate and the Pest suite. The suite runs Composer with a fresh configuration directory.

### Full suites gate merges

Pull requests run fast unit/static/control checks and selected proofs. The `merge_group` run adds the selected Swamp fixture shards. Every changed PHP project runs its full Pest suite in CI; Test Impact Analysis (`--tia`, `--locally`, `PEST_TIA`) is disabled.

### Merge queue

Orbit merges PRs through GitHub's merge queue (`ALLGREEN`, squash merge, one group at a time, 20-minute timeout):

```bash
gh pr merge <number> -R hardimpactdev/orbit --squash --auto --match-head-commit <SHA>
```

### Deliver the queue's commit on main

Pushes to `main` run under a per-commit concurrency group (`ci-${{ github.workflow }}-${{ github.sha }}`). `bin/ci-tree-receipt` and `bin/ci-delivery` verify that the merge queue tested the exact tree, promote the queue's `web-queue-<run>-<attempt>` artifact to `web-dist-<sha>` (without re-running `web`), prepare Gateway release inputs, and dispatch `orbit-cli-release.yml` when CLI or agent sources (`apps/agent/scripts/source-commit`) changed.

### Self-hosted shard runners

Self-hosted runners live in the shared `self-hosted, hardimpact, orbit-shard` pool (`slots = 10`, five Sabre and five Shark runners). `tools/ci-runners/setup.sh` provisions each runner with `ACTIONS_RUNNER_ACTION_ARCHIVE_CACHE`, `job-started-hook.sh`, and pinned Deno/Python/Ansible tools. It also adds a `Restart=on-failure` drop-in, so systemd restarts a runner that crashed or was OOM-killed. Run `setup.sh register <name>` again to give an existing runner the drop-in.

### Self-hosted fixture shards

Selected Swamp shape fixtures run in `merge_group` and task-handoff pushes on the self-hosted shard pool (two workers per shard). Budget limits in `.github/ci/checks.toml` target a 5-minute PR wall time: `shard_seconds = 150`, `shard_deadline_seconds = 210`, `shard_ceiling_seconds = 240`, `unit_ceiling_seconds = 180`, `runner_shards = 21`, `pr_shards = 20`, `self_hosted_shards = 10`, `slowest_runner_factor = 1.15`. Run `bin/ci-units cuts` to inspect shard packing; jobs track elapsed time via `ORBIT_JOB_STARTED_AT`.

For a hosted fixture with a [known capacity gap](/decisions/0262-prove-changed-operations-on-the-pull-request), a resource rename can select just its `mandatory_cases`. The fixture and its shared inputs must differ only in references to the renamed path. If an independently declared `phase_inputs` path changes at the same time, its `mandatory_cases` also run. A change to test behavior, the registered case list, or any other input keeps the normal selection rule.

When a task for container hosts changes persistent fixture state, regenerate saved boundaries with `deno run -A swamp/tests/_support/regenerate_host_image_boundaries.ts --write` (`--check` to verify without writing).

### The proof run job

When `ORBIT_PROOF_ENABLED=true`, `proof-eligibility` and `proof-run` (plus `proof-outside.yml` for forks and `ci-proof-manual.yml` for manual runs) execute `bin/ci-proof-run` against the PR head (`timeout-minutes: 275`, `WAIT=270m`). The wrapper forwards the CLI's progress, including the ID of the proof Operation it follows, to the job log while the proof runs. On cancel, GitHub signals only the step's own process, so the step `exec`s the wrapper. The wrapper passes the first signal to the CLI, which cancels the proof. A pull request's proof key names the pull request, so a newer push also cancels the older proof at the Gateway.

Same-repository PRs pass the merge base of the target and head. The planner checks every path in the local diff against the head’s selection list. An unmapped path fails planning with `proof.path_unmapped`, even if GitHub omits it from the comparison. For paths still changed, the planner and Gateway retain every valid earlier proof under its current command name. At the 300-file limit they select every cases file. See [The proof CI](/reference/feature-flow#the-proof-ci).

When a blocking proof is selected on a same-repository pull request, `Required checks` waits for it through the jobs API (`bin/ci-delivery`). On a fork pull request it reads the `Orbit outside proof` commit status once instead and fails unless it passed.

With a selected proof, the `timeout-minutes` of `Required checks` is 360, the GitHub-hosted maximum. Without a selected proof it is 2, and no polling happens. A jobs-API error during the wait, such as an HTTP 502, is logged and retried. The proof's 275-minute budget, plus 5 minutes for reporting, starts when `Required checks` first sees `CI proof` as `in_progress`. While the proof is queued for an `orbit-proof` runner, `Required checks` waits up to 70 minutes. After that it fails and names the proof's state.

## Local checks and gates

### The scoped task check

In a task copy, `bin/task-check` runs the fast scoped gate for changed files (`--base`, `--budget` default `420`, `--only`, `--ci-time-limit`, `PIN_TESTS`) and writes `orbit-handoff/delivery.json`. It runs changed, pin, and Tasks-domain-mapped PHP tests before `bin/swamp-shape-gate`, `fixture-population`, and CI policy, alongside Pint, PHPStan, `bin/docs-impact`, flow chart and [executor action](/reference/executor#add-a-primitive) checks (also when only executor Rust changes, for its [Orbit literals](/reference/executor#no-orbit-literal)), and API fixtures.

The fixtures part lists a Deno unit as skipped when Deno exits successfully and its receipt marks every selected case as ignored. This lets a task copy run without the native Swamp proof binary. A failed case, an incomplete receipt, or a mix of passed and ignored cases still fails the unit. CI requires every selected case to pass.

When Gateway Pest workers prepare their in-memory test database, the summary preserves each worker's preparation time on both passing and failing runs. When web or API files change, `web-check` ensures `docs/openapi.json` is fresh, runs `bun run types` and `tsc --noEmit` in `apps/web`, and fails if `bun` or `apps/web/node_modules` is missing. Any core part cut or skipped by the budget fails with exit `1`; only deferred fixture units exit `0`.

### The candidate gate

Root `composer check` runs `bin/review-check`, which verifies formatting, PHPStan, `bin/build-api`, `bin/api-fixtures --check`, docs build/lint, `cargo fmt` when Rust files changed, and web checks when web files changed.

### Web app checks

When `apps/web` or API schemas change, `bin/review-check` runs `bun run check`, `bun run build`, and generated-types verification (`src/api/schema.d.ts`). Run `bun run test` inside `apps/web` for full unit, verification-daemon, and Chromium browser coverage.

### Swamp shape gate

`bin/swamp-shape-gate` checks Swamp control rules, linting, workflow validation, and shape conformance (`--only control|lint|validate|shape`). Without Swamp credentials, `--only validate` exits `78`.

### Formatters run in fix mode

Local `composer check` and `bin/task-check` run Pint and Rector in fix mode so style fixes land automatically; CI runs check-only verification.

### Findings are fixed, not silenced

PHPStan runs at level 9 across all four PHP projects. Fix root causes instead of adding baselines, `@phpstan-ignore`, `assert()`, or inline `@var` casts.

### Parallel processes

`bin/check-processes` (`tools/check-processes.php`) computes safe parallel worker counts from available RAM (640 MiB reserve, 1,664 MiB per worker), overridable via `ORBIT_CHECK_PROCESSES`.

### Gateway test time limits

`apps/gateway/phpunit.xml` enforces a 5-second default per-test limit, with explicit `#[Large]` attributes for slow tests. `apps/docs/phpunit.xml` sets `enforceTimeLimit="false"`.

The limit counts the whole test: its setup, its body and its teardown. A migration inside it costs 1.4 to 3.3 s, so a test copies a migrated database instead of running `migrate` or `migrate:fresh`. `TestCase` migrates the in-memory database once per process, before any test's limit starts. A test that runs the Gateway in another process on a SQLite file of its own copies that database with `Tests\Support\MigratedDatabaseCopy::write($path)`.

A size attribute belongs on a class, which a Pest file cannot give its generated class, and PHPUnit refuses the group names `medium` and `large` on a test. A test whose cost is its subject, such as a 5,001-commit Git fixture, names its budget with `Tests\Support\TimeBudget::seconds(N)` and the measured cost beside it. A budget never stands in for removing a migration or a booted process.

### Gateway tests and privilege

`TestDatabaseGuard` and `TestDatabaseEnvironment` refuse to run tests against non-test databases (`ORBIT_TEST_DATABASE`). Never run `bin/test` or `cargo test` as root; privileged tests are marked `@group` / `--ignored` and run explicitly on disposable Linux hosts.

## Generated artifacts

Derived files stay out of Git and are regenerated by `composer docs-build` and `bin/build-api`: `docs/docs.json`, `docs/flows-data.js`, `docs/generated/context.json`, `docs/openapi.json`, `apps/gateway/resources/mcp/tools.json`, and `apps/web/src/api/schema.d.ts`.

## Caches and checkout seeding

### Main caches come only from clean main

### Only main CI publishes

### CI cache refs

### Seed a checkout

`ci.yml` does not publish `refs/orbit/ci-cache/*` refs or `ci-cache-*` artifacts; `bin/ci-cache-ref` remains in the repository only for legacy consumers. Development checkouts and task copies inherit dependencies and build state from their Project's default container seed (`seed-<commit>`) via `bin/bootstrap` fingerprint caching ([Lifecycle](/reference/development-containers#lifecycle)).
