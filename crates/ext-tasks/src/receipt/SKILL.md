---
name: orbit-receipt
description: Leave the delivery or review receipt for the current Orbit task turn.
---

# Orbit task receipts

From the task checkout, pass the Conn `runId` for your role prompt to
`~/.orbit/orbit-receipt <turn-id>` and send one JSON object on standard input.
Read the prompt's `runId` in the Conn thread named in the prompt.
Write the receipt before finishing your turn. The helper resolves the Git
directory and writes to `orbit/receipts/<turn-id>.json` inside it.

Implementers include `candidate_commit` with the full commit SHA,
`check_results` as a list of objects with `command` and `status`
(`passed`, `failed`, or `skipped`), and
`verification_summary` with what they verified.

Reviewers include `verdict` (`approved` or `changes_requested`), `commit`
with the full reviewed SHA, and `blocking_findings`. Give each finding a
`category` and a `description` of the defect and its consequence. Categories are
`regression`, `destructive`, `failure_state`, `race`, `contract`,
`validation`, `outcome_missing`, `docs`, and `other`. An approved receipt
has an empty findings list and includes the pull request `title` and `body`.

Orbit reads the receipt at turn end and verifies the commit and checks itself.
