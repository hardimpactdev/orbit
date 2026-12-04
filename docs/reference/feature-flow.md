---
title: "Feature flow"
description: "Reference for the proof CI job and the case selection list. The stages of a command are in the command development pipeline."
---

# Feature flow

The [command development pipeline](/reference/command-development-pipeline) owns the six stages of a command change. This page covers the proof CI job and `swamp/proof/selection.txt`.

## Terms

These two terms separate Orbit-owned files from user workloads on a Node:

| Term | Meaning |
| --- | --- |
| Orbit footprint | Files and units Orbit owns: the agent, CLI, Gateway code, and rendered Orbit configs. |
| Workload state | User resources on Nodes: Instances, Processes, containers, Caddy sites, firewall rules, `.env` files, and role config. |

## The proof CI

`proof-run` in `.github/workflows/ci.yml` runs [`orbit proof:run`](/cli/proof/run) via `bin/ci-proof-run` on a self-hosted runner enrolled in the private network ([The proof run job](/reference/implementation-loop#the-proof-run-job)). When enabled (`ORBIT_PROOF_ENABLED=true`), a selected proof is part of `Required checks` and blocks merge; there is no report-only mode ([ADR 0262](/decisions/0262-prove-changed-operations-on-the-pull-request)). Execution on the Gateway is controlled separately by `proof.execution` ([the execution switch](/cli/proof/run#the-execution-switch)).

### How `proof-run` executes

The job selects and runs cases against the PR head without checking out the PR code onto the runner:

- `bin/ci-build-plan` reads `swamp/proof/selection.txt` and fails planning with `proof.path_unmapped` for any unmatched path in the full local diff.
- `proof-run` runs `orbit proof:run HEAD --base BASE` with a run/attempt idempotency key.
- `BASE` is the merge base of the PR’s base and head, as `bin/ci-build-plan` computes it.
- Orbit applies the head’s selection list to the full diff from that merge base.
- Each earlier non-merge commit can add commands for paths that still differ at head.
- A valid earlier mapping selects its cases file under its head declaration, even after a later `skip`.

An earlier spelling that disagreed with its cases file is ignored only when the head maps the same still-changed path to the command the same file declares at head. Otherwise both CI and the Gateway fail with `proof.selection_invalid`.

The proof run itself:

- The workflow timeout is `275` minutes (`WAIT=270m` in `bin/ci-proof-run`: admission wait plus execution budget). A new push or cancelled job cancels the active proof run.
- The job summary lists cases, uncovered paths, and a private receipt link without command output or hostnames.
- A run with uncovered paths and no cases passes and states that clearly; a capacity failure or any failed/unrun selected case fails the job.
- Proof tests the PR head, not `main` after merge.

### Fork pull requests and guards

Fork PRs never run `proof-run` automatically:

- A maintainer must approve the exact head commit and add the `run-proofs` label, which triggers `proof-outside.yml` and reports the `Orbit outside proof` status.
- Pushing a new commit removes the label, cancels the prior proof, and requires fresh approval and re-labeling.
- `proof-run` only runs for same-repository PRs (`head.repo.full_name == github.repository`) on the Sabre/Shark shard runner pool (`self-hosted, hardimpact, orbit-shard`), pinned by `tools/test_ci_runner_policy.py`.
- The job passes no secrets, proof copies hold no real model keys, and Orbit refuses commits not on a repository branch.

## Choose the cases

### Instance execution coverage

CI checks **Instance execution proof coverage** for files executed by Nodes during `instance:create`, `instance:clone`, `instance:migrate`, and `instance:destroy`. While a command has no real passing Operation case (exit `0`, terminal `succeeded`, not `fails_today`), touching its execution files emits a warning. Once a command has a real case in base or head, failing to select any real case fails build-input selection.

### Selection list (`swamp/proof/selection.txt`)

`swamp/proof/selection.txt` maps changed path globs to commands. Both `bin/ci-build-plan` and Orbit read the list from the tested commit:

```text
# path glob                                           selects
docs/**                                               skip
**/*.md                                               skip
apps/web/**                                           skip
swamp/workflows/workflow-operation-firewall-direct.yaml firewall:allow firewall:deny firewall:remove
swamp/proof/firewall/allow.cases.yaml                 firewall:allow
swamp/workflows/workflow-vault-sync.yaml              none: no case yet
```

| Value | Meaning |
| --- | --- |
| `skip` | Needs no proof (docs, charts, web app). |
| `<family>:<command>` | Selects listed commands; code changes run the whole file, while cases-only edits run affected entries. |
| `*` | Runs every case (not used in the list). |
| `none: <reason>` | Listed as uncovered without failing the run. |

Each command's cases live at `swamp/proof/<family>/<command>.cases.yaml` (extra colons become `-`, such as `deploy-step-create.cases.yaml`). Missing files report `no cases file for COMMAND`; files with `cases: []` report `none: no case yet`.

Matching rules:

- Last matching line wins; documentation globs (`**/*.md`, `**/*.mdx`, `**/*.mmd`) stay at the bottom.
- Unmapped paths fail with `proof.path_unmapped`; malformed lines fail with `proof.selection_invalid`.
- Renames and deletes match both old and new paths; editing `selection.txt` alone selects nothing.
- A final base-to-head comparison with 300 or more changed files, a missing selection list, or `--all` selects every cases file.
- Each file supplies its `command`. An explicit head mapping to a different command fails with `proof.selection_invalid`.
- Two names mapped at head to one cases file must both match it.
- The check also applies to a cases file with no case yet.
- A read error fails the selection. Only a path absent from the commit's tree counts as missing.

#### One grammar in CI and Orbit

`bin/ci-build-plan` reads proof inputs exactly as Orbit does. `tools/fixtures/proof-parser-parity.json` holds the inputs both must agree on, and a Python test and a Pest test run it.

In the selection list, a line holds a glob and its value, separated by ASCII whitespace. A line that starts with `#` is a comment. `**` crosses directories, `*` stays in one name, and `?` matches one byte. A glob that starts with `/` or holds any of `\ [ ] { } !` is malformed.

Cases files and `batches.yaml` are YAML mappings. These fail with `proof.selection_invalid`:

- duplicate keys, where `80` and `"80"` count as one key
- `?` keys, and keys that are not strings or integers
- integer keys at the top level
- a second document
- a flow mapping entry without `: ` after its key, such as `{branch:main}`, `{a :b}` or `{a}`
- a pair in a flow sequence with a quoted key, such as `["a": b]`

Merge keys (`<<`) work. The mapping's own keys win, then the first merged mapping.

CI also refuses some input that Orbit accepts, so it fails closed where it cannot copy Orbit:

- explicit tags, such as `!!str`
- `[a:]`, `[?a]` and an empty entry such as `[a, , b]`
- plain numbers and dates that YAML 1.1 reads as the value of another spelling, such as `1:30`, `017`, `0b101`, `+1`, `3.` and `2026-12-04`. Quote them.

CI reads every revision of these files with this grammar: the head, the merge base, and both sides of the case comparison.

CI cannot copy Symfony exactly, so it does not trust its own reading to say that nothing changed. When the text of a cases file or `batches.yaml` changes, CI tests each changed region on its own. Applied to the merge base alone, or undone at the head alone, the region must change CI's reading. If it changes neither, CI selects every case of the file, or of every file for `batches.yaml`, with the reason `selection uncertain`. Orbit then reads the file itself and reports any parse error. Instance execution coverage treats such an edit as a coverage change.

Two kinds of region select nothing, because Symfony and CI both skip them: lines that are blank or only a `#` comment, and trailing spaces. This holds only outside a flow collection or a scalar that spans lines. The corpus's `edits` section proves each claim against Symfony. The selection list needs no such check: CI reads it with a byte-for-byte copy of Orbit's reader.

### Case-level narrowing

After selecting commands, the runner narrows to affected cases:

1. Expand base and head case definitions (fixtures, vars, variants, fleet settings, batch setup).
2. Publish `proof-selection.json` bound to the exact head and merge base.
3. The Gateway validates the artifact and runs only the selected case IDs in their required batches.

Expired, mismatched, or uncertain results fall back to whole files. Command code changes, tooling/runner changes, or parse errors disable narrowing and run the whole file. Valid selection reasons are `changed`, `added`, `uses changed fixture`, `uses changed var`, `batch setup changed`, `file settings changed`, `command code changed`, `proof tooling changed`, and `selection uncertain`. An edit that only adds or changes comments, blank lines or trailing spaces selects nothing. Other formatting selects the whole file ([One grammar in CI and Orbit](#one-grammar-in-ci-and-orbit)), and a verified zero-case selection succeeds without allocating a copy.

`fails_on_base: true` stays in case files as metadata for merge-base replay ([Opt into merge-base replay](/reference/verification-cases#opt-into-merge-base-replay)), which is currently unexecuted in container copies.
