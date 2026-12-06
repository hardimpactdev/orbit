---
title: "ADR 0277: Run proofs as standalone jobs and retire the proof Operations"
sidebarTitle: "0277 Standalone proof jobs"
description: "In progress. A proof is one repository entry point, runner.py job <family>:<command>, run inside a copy of the base snapshot. No orbit command and no Gateway Operation runs a proof. proof.run, proof.command, proof.verify and the proof pool go; CI makes its own copy on a self-hosted runner for each changed command."
---

# ADR 0277: Run proofs as standalone jobs and retire the proof Operations

A proof is one entry point in this repository: `python3 swamp/proof/runner/runner.py job <family>:<command>`. It runs inside a copy that holds the nested fleet: it builds the checkout, resets the nested fleet to its `base` snapshot for each batch, sets up and runs the cases, writes the verdict JSON, and exits 0 only when every case passed ([verification cases: the proof job](/reference/verification-cases)). No orbit command and no Gateway Operation runs a proof. The Gateway under test does not orchestrate its own proofs.

So the proof Operations go: `proof.run`, `proof.command`, `proof.verify` and the warm proof pool's drain and resume. CI makes its own copy of the base snapshot on a self-hosted runner and runs the job once for each command whose inputs changed.

## Status

In progress.

Decided by the owner on 2026-12-04 (no orbit command and no Gateway Operation runs a proof) and on 2026-12-06 (retire the proof Operations in phase 1 of the [Rust Gateway migration](/decisions/0271-run-operations-on-a-gateway-state-machine-over-nats), and move CI in the same release).

Principle: [One way, one name](/mission#principles): the migration clone, an operator and CI run the same proof job, so it cannot drift. It also serves [Lean](/mission#principles): the proof admission, its copies, its projections, three Swamp workflows and their budgets go.

Open:

- Whether the seed and CI-places layer goes in the same release. This layer is `instance.seed_copy`, the proof seeds on each CI Node, the seed listener and its firewall rules, the seed hold, and the CI places that proof copies hold ([ADR 0260](/decisions/0260-share-ci-places-between-runners-and-proof-copies)). Only proof copies use it.
- Which identity the CI runner uses to make copies. The proposal: the host-level `orbit-proof` runners, with an Incus client certificate confined to a restricted project `orbit-ci-proof`.
- How many CI copies each host takes while migration clones also run.

## Context

- **CI today:** CI proves a pull request with `orbit proof:run`. It becomes a `proof.run` Operation. That Operation admits one `proof.command` per shard. Each shard owns a task group, a copy of the proof Project's default, CI places and vault copies of the dev-deploy secrets. The shard runs the Swamp workflow `operation-proof-run-copy`, which runs a `proof.verify` child (`proof-fleet-verify`), which runs the runner's batches. PHP projections settle the run and remove the copies.
- **What that cost:** the runner had to be an enrolled Node that the Gateway trusts by its WireGuard address. A proof waited in the Gateway's admission queue: #4629 waited 63 minutes and ran 88. A failing seed or dev-deploy step left cases "unrun, infrastructure".
- **What phase 1 already uses:** each operation is proven with `runner.py job` in a fresh clone of a base snapshot, made with `incus copy`. On Beast that takes about 14 s for the copy and 84–103 s for a job. The pull requests into the migration branch skip the `proof:run` gate.
- **Why not migrate:** moving the proof Operations to the Rust Gateway and the executor needs generic remote execution of a Python program in a copy. That breaks the executor's native primitives and rebuilds what this decision retires.

## Decision

A proof is a standalone job in the repository. CI copies the base snapshot itself, and the Gateway's proof Operations are retired.

### A proof is a standalone job

`runner.py job <family>:<command>` is the one way to prove a command. `--case` and `--batch` narrow it to the cases a change selects; the verdict then says `partial`. The job uses neither the orbit CLI nor the Gateway API to start, place or settle itself.

### CI copies the base snapshot itself

For each pull request, CI reads `swamp/proof/selection.txt` and makes one entry per selected command. A change to a command's code runs its whole cases file. A change only to cases or fixtures runs the changed cases and the users of a changed fixture. A docs-only change runs nothing ([ADR 0262](/decisions/0262-prove-changed-operations-on-the-pull-request) keeps this rule). For each entry, a self-hosted runner does these steps:

1. It copies the base snapshot into a disposable copy.
2. It checks out the pull request head and installs that commit's prebuilt Rust Gateway.
3. It streams the Swamp Club key into the copy on standard input. The key comes from a per-boot tmpfs cache on the host. It is never a GitHub secret, an argument, a log line or a file on the runner's disk.
4. It runs the job.
5. It keeps the verdict and the evidence as artifacts.
6. It destroys the copy. A janitor removes any copy that a killed job left.

The proof blocks the merge as part of `Required checks`. An outside pull request keeps today's trust gate: a maintainer approves the exact head and adds the label `run-proofs`.

### The proof Operations are retired

These go, with their tests and docs pages:

- the routes `POST /api/v1/proof/run`, `proof/verify`, `proof/pool/drain` and `proof/pool/resume`, with their MCP tools;
- the commands `orbit proof`, `proof:run`, `proof:pool`, `proof:pool:drain` and `proof:pool:resume`, with the SDK requests;
- the kinds `proof.run`, `proof.command` and `proof.verify`, with their budgets, admission, projections and Rust report evaluators;
- the Swamp workflows `operation-proof-run-copy`, `proof-fleet-verify` and `proof-fleet-verify-batch`;
- the CI jobs that call `orbit proof:run`.

For one release, the four paths answer `410` with the error code `proof.retired`, so an old CLI, MCP client or CI job fails and says where proofs went.

### Order: `main` always keeps a proof gate

The surface goes first. The CI job starts in shadow mode on the migration branch. It does nothing until its runner exists, and it compares its verdicts with the migration-clone proofs. Then it becomes blocking there. The Operations and their engine go only once that job is ready. The release that merges the migration branch into `main` brings the new job: from then on it gates every pull request into `main`. Before that release deploys, every open `proof.*` Operation ends while the old Gateway still runs, so that its copies are destroyed.

## Rejected alternatives

- **Migrate the proof Operations to the Rust Gateway.** It needs a generic "run this program in a copy" executor action, about 3–5 days, and it rebuilds what the 2026-12-04 decision retires.
- **Keep them on PHP and Swamp outside phase 1.** It leaves a Swamp path behind the Rust Gateway.
- **Run CI copies from the unprivileged runner containers.** A container cannot drive the host's Incus without getting host root.
- **Keep the Club key as a GitHub secret.** It adds a copy of the key outside the hosts. The hosts already cache the key in tmpfs on each boot.

## Consequences

- A proof costs minutes, not hours: one copy per selected command, run in parallel. No Gateway admission queue sits in front of it.
- The runner needs no Gateway trust and no WireGuard identity. It needs Incus access on its host, confined to one project.
- A failed copy or reset fails the check, instead of leaving cases unrun.
- Each command's inputs must be mapped in `selection.txt`. A path that matches no line fails the plan.
- [ADR 0260](/decisions/0260-share-ci-places-between-runners-and-proof-copies) loses its proof half: proof copies no longer take CI places. [ADR 0262](/decisions/0262-prove-changed-operations-on-the-pull-request) keeps its rule (prove each changed operation on the pull request), with this job in place of `proof:run`.

## Affects

- Components: apps/gateway, apps/cli, apps/docs, packages/php-sdk
- ADRs: changes [ADR 0260](/decisions/0260-share-ci-places-between-runners-and-proof-copies) (proof copies no longer take CI places) and [ADR 0262](/decisions/0262-prove-changed-operations-on-the-pull-request) (the proof job replaces `proof:run`); builds on [ADR 0271](/decisions/0271-run-operations-on-a-gateway-state-machine-over-nats).
- Detail: [Verification cases: the proof job](/reference/verification-cases#the-proof-job), [Implementation loop: CI](/reference/implementation-loop#ci), [Feature flow](/reference/feature-flow), [Command development pipeline](/reference/command-development-pipeline).
- Verify: `python3 -m unittest discover -s swamp/proof/runner/tests`, `runner.py job proof:retired` in a copy, `composer docs-build && composer docs-lint`.
