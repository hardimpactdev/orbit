---
name: swamp-flow
description: Routes implementation and review of an Orbit command's Swamp workflow. Use for changes under swamp/workflows.
---

# Build a Swamp flow

Start from the command's chart and public page. The [chart README](../../../docs/cli/README.md) owns design rules; [flow-tighten](../flow-tighten/SKILL.md) is a critique checklist. The binding [Swamp shape guide](../../../swamp/docs/swamp-shape.md) alone owns machine execution, placement, secrets, callbacks and result transport. Do not copy grandfathered workflows as templates.

Load the official [swamp skill](../../../.agents/swamp-upstream/skills/swamp/SKILL.md) for native CLI and workflow mechanics. Use the [porting reference](../../../docs/swamp/porting.md) for Orbit integration and [ansible-phase](../ansible-phase/SKILL.md) for playbooks.

For a family migration, drive the [family routing proof](../route-gateway-family/SKILL.md) through the ordinary PHP Gateway. Keep per-family fixtures and native histories independent so families can be proved concurrently.

## Implement and check

1. Prepare the chart, page and cases through [preparing-commands](../preparing-commands/SKILL.md). Preserve public edge cases and admission rewrites. Explain phase-order changes in the PR.
2. Change admission, workflow and terminal projection together. Keep Gateway-consumed selectors stable or update their declarations. Check parent and child workflow callers before deleting replaced assets.
3. Build and prove in one [task copy](../../../docs/reference/tasks.md#build-a-feature-in-one-copy), never production serve. Follow [verifying-commands](../verifying-commands/SKILL.md) for nested-fleet receipts and current limits. Repair proofs start from broken or stale state, not setup that makes the write a no-op.
4. Run the changed logic's tests, `bin/check-flows`, `bin/check-operation-kinds` and `bin/swamp-shape-gate` before pushing. The gate owns the pinned tools and credential-dependent validation; report its skips. The operation-kind check covers execution-copy grants that native CEL validation cannot.
5. Follow the [porting review checklist](../../../docs/swamp/porting.md#pr-and-review-checklist) for budgets, proof and deletions, then [developing-commands](../developing-commands/SKILL.md) for independent review, PR and CI. Documentation-only and deletion-only changes need no fleet receipt.

## Swamp tests

A test file under `swamp/tests/` may have a record, `.github/ci/fixtures/<file>.toml`. A file without one has the default cost, 30 s, and nothing to register.

- Run one file as CI does: commit, run `bin/ci-units plan --base origin/main --head HEAD --plan-json /tmp/plan.json`, then `bin/ci-units run --units "$(jq -c --arg f swamp/tests/<file> '[.units | keys[] | select(split("#")[0] == $f)]' /tmp/plan.json)" --times /tmp/times.json`. The plan holds only files the change selects. This runs each planned slice, `<file>#k/n`; a bare file name runs all cases in one unit. A cut unit does not fail the run: check that each slice is `passed`: `jq -r '.[] | "\(.unit) \(.status)"' /tmp/times.json`. A Deno unit fails on an ignored or unrun case.
- After you add, remove or rename a case, copy `bin/ci-units collect --file swamp/tests/<file>` into `cases`. A Deno file with a stale list fails its unit run and `fixture-population` in `bin/task-check`. A Python file with `[case_costs]` fails the load until each case has a cost. A Python file without `case_costs` is not compared.
- Delete or rename a record with its file. A record without its file, like any table error, fails the load: `bin/task-check` reports `ci-plan` failed.
- `cost` is the file's declared seconds. A Python file is one unit. A Deno file runs as ceil(`cost` / 60) slices, at least `slices` when set, at most one per case, each plus 6 s startup. With `[case_costs]`, a slice costs the sum of its cases, and `cost` must equal the `case_costs` total. A unit above 150 s fails the load, unless its file is self-hosted and in `capacity_gap`; a running unit is stopped at 180 s.
- `fixture-capacity` fails when CI cannot place the selected units; each `CAPACITY:` row names them. Select fewer declared seconds, by touching fewer large files' records or inputs. A file in `capacity_gap` of `.github/ci/checks.toml` (ADR 0262) may overflow, its extra units named "not run", only when it is self-hosted or the change leaves the file and its record alone.

## Current hazards

- Empty fan-out and skipped jobs can move dependents or prevent cleanup. Read the shape guide's native control-flow contract before changing dependency edges.
- Keep dispatch inputs bounded. Pass required statuses, not a whole fleet's `steps` map or history-growing query.
- Manifest assets must reach the worker. A local test reading the checkout does not prove native dispatch delivered them.
- A new intent field requires Gateway admission to supply it before the served workflow reads it. Re-admit pre-release runs rather than resuming them with old input.

Update the existing owner when a rule changes. Put reusable implementation lessons in the relevant reference or `docs/solutions`, not here or in a second copy of the porting guide.
