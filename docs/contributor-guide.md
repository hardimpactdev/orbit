---
title: "Contributing to Orbit"
sidebarTitle: "Contributor guide"
description: "Prepare architecture and documentation, build a feature, and submit a complete pull request."
covers:
  - "{.agents/skills/reviewing-pull-requests/references/test-*.md,.agents/swamp-upstream/**,tools/test_ci_swamp_skills.py}"
  - "{composer.json,.gitattributes,.githooks/pre-push}"
  - bin/{bootstrap,gateway-app-key,test,pest-plain,review-check,docs-merge-check,build-api,docs-navigation,docs-flows,check-flows,dependency-audit}
  - "{apps/*,packages/php-sdk}/composer.json"
  - "{apps/*,packages/php-sdk}/phpstan.neon"
  - apps/gateway/{database/migrations/2026_12_03_000000_allow_cold_recipe_image_rebuilds.php,tests/Support/TestToolchain.php}
  - apps/docs/**
  - .github/{dependabot,workflows/ci,workflows/dependency-audit}.yml
---

# Contributing to Orbit

Ship every feature as one complete pull request containing code, tests, documentation, and any architecture decisions. New contributors working manually can start with [Your first contribution](/first-contribution).

Every change follows the same order: check architecture, update documentation, implement and prove in a task copy (with its nested fleet for fleet behavior), open a complete PR, pass review and CI, and merge through the merge queue ([stage 4](/reference/command-development-pipeline#4-pr-and-ci)). For command changes, commit the spec (chart, page, and cases) first.

## Bootstrap

Install the Composer projects and repository hooks from the root:

```bash
bin/bootstrap
```

`bin/bootstrap` installs the four Composer projects serially (sharing one download cache), generates `$ORBIT_HOME/gateway.app-key` (default `~/.orbit/gateway.app-key`) when missing, configures `core.hooksPath` to `.githooks`, and runs each project's checks. Repeat runs skip unchanged installs using fingerprint files (`vendor/.orbit-bootstrap-*`, `node_modules/.orbit-bootstrap-install`, `target/.orbit-bootstrap-fetch`); delete those records to force a fresh run.

Useful flags:

- `--skip-checks`: Install dependencies and hooks without running tests or static checks.
- `--dependencies-only`: Skip checks and Gateway key generation while still installing dependencies, changed outputs, and `.githooks`.
- `--with-bun` / `--with-rust`: Also install locked Bun (`apps/web`, `apps/desktop`) or Cargo (`apps/agent`, `apps/desktop`) dependencies ([Bun and Rust projects](/reference/bun-and-rust-projects)).

The pre-push hook runs `bin/docs-impact --gate --base origin/main` and blocks pushes when covered pages are neither updated nor waived.

## 1. Check the architecture

Read the [mission](/mission), [architecture](/architecture), and [concepts](/concepts), then inspect the docs, code, and tests for the area you are changing. Use `composer docs-context -- --component=apps/cli` (or `--concept=Cluster`) for an ordered reading list.

### Decisions ship with their feature

When a change introduces a significant architectural boundary, contract, security rule, or hard-to-reverse choice, add an ADR on the same branch marked `In progress.` and naming the mission principle it serves (`Principle:`). When the feature is complete, absorb the decision into the owning documentation page, remove the ADR file, and register its redirect in `apps/docs/config/adr-retired-slugs.php` and `docs/site.json`. See the [ADR guide](https://github.com/hardimpactdev/orbit/blob/main/docs/decisions/README.md).

## 2. Write the documentation

Update affected pages under `docs/` before writing code, in present tense, describing user-visible behavior, limits, and failures. Bug fixes that restore documented behavior and behavior-preserving refactors need no doc edits. If code, tests, docs, and ADRs disagree, stop and resolve the conflict explicitly.

### Docs impact stays in the repository

Run `bin/docs-impact` against the merge base with `origin/main` to list pages covering your planned paths:

```bash
bin/docs-impact --base <start-commit> --paths <planned-path>
```

The checker maps every CLI family via `DocsImpact::CLI_FAMILIES` to `docs/cli/<family>/index.mdx`; register new families and pages in the same PR. Both `bin/task-check` and CI's Docs job run `bin/docs-impact --gate`. When a covered page genuinely needs no update, add a waiver line to the **PR body** (or the local file pointed to by `--pr-body-file`, `ORBIT_DOCS_PR_BODY_FILE`, or `<git-common-dir>/orbit/proposed-pr-bodies/<branch>.md`):

```text
Docs-unaffected: docs/reference/tasks.md: Fixes implementation to match documented behavior.
```

### One documentation corpus

Rebuild derived files and run the linter from the repository root after editing docs:

```bash
composer docs-build
composer docs-lint
```

Generated artifacts stay ignored by Git (`docs/generated/context.json`, `docs/openapi.json`, `apps/gateway/resources/mcp/tools.json`, `apps/web/src/api/schema.d.ts`, `docs/docs.json`, `docs/flows-data.js`). `composer docs-lint` enforces structure, links, and prose style (`orbit.docs_prose_style` rejects em dashes, filler phrases, and vague headings). `bin/build-api` regenerates the OpenAPI spec and MCP tool manifest; `bin/docs-merge-check` verifies navigation and generated-file merges; CI publishes the built docs to the `docs-site` branch.

### Parallel command families

Command families register in separate files so parallel PRs do not conflict on central registries:

| Surface | Registration path |
| --- | --- |
| Gateway service provider | `apps/gateway/app/Domains/<Domain>ServiceProvider.php` |
| API routes | `apps/gateway/routes/api/<family>.php` |
| Operation kinds | `apps/gateway/app/Domain/<Domain>/operation-kinds.php` |
| CLI vocabulary | `apps/cli/app/CommandVocabulary/<family>.php` |
| Docs navigation | `docs/navigation/<page-or-family>.json` |

### Port a Gateway family to Rust

Port one family at a time behind the ordinary PHP Gateway. PHP serves the existing address, accepts CLI and dashboard HTTP requests, and translates each MCP tool call into an internal API request. Select the backend at the matched API route. A mixed MCP batch can then call two families with different owners. PHP serves tool discovery, batch responses and the existing Operation polling route.

Family owners can develop in parallel. Each owns their family's named routes, reads, mutations and approved Swamp cases. Pin the PHP reference revision and record any behavior changes that land there during the port. Before enabling the family, compare the candidate against the current PHP contract and rerun affected cases. Give shared ingress, Operation storage and engine consumer changes one integration owner. Use separate fixture names, databases, sockets and buses so one run cannot settle another run's messages.

Prove each family twice at different boundaries. First prove its behavior on a disposable target against its approved cases. Then send its HTTP, MCP and CLI requests to the ordinary Gateway address, identify the responding backend, and poll every accepted mutation to its terminal result. Include a PHP-owned family in the same run. An executor primitive proof covers only the host action. The firewall spike uses a [private socket setting](/reference/gateway-environment#firewall-routing-in-the-development-spike).

For a read-only family, identify who validates inputs, checks access, redacts the response and records successful and failed reads. Compare both backends using the same data and sampling settings. Check the Operation count before and after each request. Activity can be proved on a separate database and socket while a write family exercises its workers.

For a write family, choose the worker when the Operation and its steps are committed. A route setting can change between admission and the executor's receipt. In the firewall spike, PHP owns the two durable subscriptions and the Node authentication callout. PHP runs its own Operations and forwards events and receipts for marked firewall Operations to a private Rust worker. See [firewall worker ownership](/reference/gateway-engine#firewall-worker-ownership-in-the-development-spike).

Prove a PHP-owned background write and a Rust-owned write against the same authenticated bus. Stop the Rust worker with work outstanding. Check that PHP progresses, the Rust delivery stays on the bus, and restarting the worker finishes the original Operation with one target effect. Switch the public route back and retry a keyed write. Before releasing the worker, verify that its Operations have drained. A production rehearsal must use the release's service identities, supervisor, sockets, database and eligible Nodes.

For families that publish dashboard events, attach an authorized subscriber before admission. Compare the public payload, channels, IDs and sequence with stock PHP, including during replay and recovery. Check public polling separately. Where PHP also has a native workflow for targets missing an executor action, exercise a target that actually reports that capability gap and trace the queued Operation to its target effect.

## 3. Implement and verify

Keep project-specific implementation details in each project's `AGENTS.md` (mirrored via `CLAUDE.md`) and `.agents/skills` (symlinked at `.claude/skills`).

### Checks that need no network

All four Composer projects (`apps/gateway`, `apps/cli`, `packages/php-sdk`, `apps/docs`) run offline tests and static checks:

- **Per-project:** `composer test` and `composer check` inside the project directory.
- **Root PHP suites:** `bin/test` runs all Composer suites (use `bin/pest-plain` for clean output without ANSI formatting).
- **Task copy gate:** `bin/task-check` runs scoped Pest, Pint, PHPStan, `docs-impact`, `swamp-shape-gate`, CI policy, and API fixtures for changed paths ([The scoped task check](/reference/implementation-loop#the-scoped-task-check)).
- **Local full gate:** Root `composer check` runs `bin/review-check` ([The candidate gate](/reference/implementation-loop#the-candidate-gate)).

### Static analysis

Every PHP project runs PHPStan at level 9 plus Pint and Rector (`composer check`). Formatters run in fix mode locally ([Formatters run in fix mode](/reference/implementation-loop#formatters-run-in-fix-mode)).

- Fix findings in code rather than silencing them with baselines, `ignoreErrors`, `@phpstan-ignore`, `assert()`, or inline `@var` casts ([Findings are fixed, not silenced](/reference/implementation-loop#findings-are-fixed-not-silenced)).
- `tools/phpstan/orbit-rules.neon` disallows `strtotime()` and inline `@var` overrides (`NoInlineVarOverrideRule`). The only permitted `ignoreErrors` entry is the `count: 3` entry on `ToolCommand.php` in `apps/cli/phpstan.neon`.

### Gateway tests on macOS and Linux

Gateway tests use `Storage::fake('local')`, `WithCommittedSqliteDatabase` for committed SQLite checks, and the database safety guard ([Gateway tests and privilege](/reference/implementation-loop#gateway-tests-and-privilege)). On macOS, install the GNU tools and Caddy required by `TestToolchain`:

```bash
brew install bash coreutils gnu-sed findutils caddy
```

To run Linux-only Gateway tests from macOS, point `ORBIT_LINUX_TEST_HOST` (optional `ORBIT_LINUX_TEST_TIMEOUT`) at a Linux host. See [Gateway test time limits](/reference/implementation-loop#gateway-test-time-limits) and [Parallel processes](/reference/implementation-loop#parallel-processes) for execution limits. Docs tests (`apps/docs/phpunit.xml`) do not enforce a per-test wall-clock limit.

## Dependencies

Dependabot opens one daily multi-ecosystem update PR across Composer, Bun, and GitHub Actions pinned by full SHA. Keep Vite+ and its `vite` / `vitest` overrides aligned across `apps/web/package.json`. Run `composer audit:dependencies` (`bin/dependency-audit`) locally; `.github/workflows/dependency-audit.yml` runs nightly.

## Review and merge

CI runs all affected PHP suites (`gateway-tests`, `gateway-real-clients`, `cli-tests`, `sdk-tests`, `docs`), `web` (unit, verification, browser), `agent` (Cargo check, Clippy, test), `swamp`, `proof`, and `ci-policy` ([Full suites gate merges](/reference/implementation-loop#full-suites-gate-merges)).

### Review reproduces on a topology

Contributors do not need Incus machines. Maintainers and Orbit's independent reviewer reproduce fleet changes inside a task copy's nested fleet before approving merge, recording the tested commit, commands, exit codes, and resulting state.

Once `Required checks` and review pass, queue the PR for squash merge on its exact verified head ([Merge queue](/reference/implementation-loop#merge-queue)):

```bash
gh pr merge <number> -R hardimpactdev/orbit --squash --auto --match-head-commit <SHA>
```
