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

- The workflow timeout is `275` minutes (`WAIT=270m` in `bin/ci-proof-run`: admission wait plus execution budget).
- A new push or cancelled job cancels the active proof run. The step `exec`s the wrapper. The runner's SIGINT then reaches the CLI, and the CLI cancels the Operation.
- A newer proof of the same pull request cancels its older proofs at the Gateway ([Cancel a proof](/cli/proof/run#cancel-a-proof)).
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

#### One selection-list grammar in CI and Orbit

`bin/ci-build-plan` reads the selection list with a byte-for-byte copy of Orbit's reader. A line holds a glob and its value, separated by ASCII whitespace. A line that starts with `#` is a comment. `**` crosses directories, `*` stays in one name, and `?` matches one byte. A glob that starts with `/` or holds any of `\ [ ] { } !` is malformed. The `selection` section of `tools/fixtures/proof-parser-parity.json` holds the lists both readers must agree on, and a Python test and a Pest test run it.

#### How CI selects cases from changed lines

CI does not compare its own YAML reading of a cases file to decide which cases changed. CI reads YAML with PyYAML and Orbit with Symfony, and the two disagree on some input. Instead, CI maps each changed line of the diff to the case that holds it, on the merge-base side and on the head side. A case runs from its item in the top-level `cases:` list to the next item. Its id is the `id:` line at the item's mapping column.

- A changed line inside a case selects that case and all its variants.
- An added or renamed case gets the reason `added`. An edited or moved case gets `changed`.
- A removed case selects nothing, because the head has no such case.
- A changed line outside every case selects the whole file with `file settings changed`. Examples are the header, `command`, `vars`, `fixtures`, `waits` and `uncovered`.
- An edited case that defines an anchor used elsewhere in the file also selects the whole file.
- In a file with `spread`, the runner places cases on Nodes in file order. CI also selects every case whose Node changes.
- An edit only to a case that waits for a named reason selects nothing, because Orbit never plans such a case.

A touched case also selects the cases on the other side of the diff that hold its unchanged lines. For example, deleting the line `- id: b` moves the rest of case `b` into the case before it, so that case is selected too. When a selected case runs, Orbit parses the whole file and reports any parse error.

Some edits select nothing, because Symfony and PyYAML both skip them: lines that are blank or only a `#` comment, and trailing spaces. This holds only outside a flow collection or a scalar that spans lines. The `edits` section of the corpus records the selection for each sample edit, and the Pest test proves against Symfony that every skipped edit reads as no change.

CI fails closed and selects the whole file with `selection uncertain` when the text does not show the cases plainly:

- PyYAML cannot read either side.
- There is not exactly one block `cases:` line, or the list is a flow list.
- A line, or a line of a value that spans lines, is under-indented in the list.
- A case has no plain `id:` line, for example an id from a merge key.
- A tab is used as indentation, or a line break appears that only one parser sees.
- The ids that the text shows differ from the ids PyYAML reads.

In `batches.yaml`, any change except blank lines, comment lines and trailing spaces selects every case of every cases file, with `batch setup changed`.

### Case-level narrowing

After selecting commands, CI narrows each cases file to affected cases:

1. Map the changed lines of the cases file and `batches.yaml` to cases ([How CI selects cases from changed lines](#how-ci-selects-cases-from-changed-lines)), and expand the selected cases to their variants with the runner's definitions.
2. Publish `proof-selection.json` bound to the exact head and merge base.
3. The Gateway validates the artifact and runs only the selected case IDs in their required batches.

Expired, mismatched, or uncertain results fall back to whole files. Command code changes, tooling/runner changes, or parse errors disable narrowing and run the whole file. Valid selection reasons are `changed`, `added`, `uses changed fixture`, `uses changed var`, `batch setup changed`, `file settings changed`, `command code changed`, `proof tooling changed`, and `selection uncertain`. An edit that only adds or changes comments, blank lines or trailing spaces selects nothing. Other formatting selects the case that holds it, or the whole file outside every case. A verified zero-case selection succeeds without allocating a copy.

`fails_on_base: true` stays in case files as metadata for merge-base replay ([Opt into merge-base replay](/reference/verification-cases#opt-into-merge-base-replay)), which is currently unexecuted in container copies.
