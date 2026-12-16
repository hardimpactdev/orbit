---
name: orbit-receipt
description: Leave the delivery or review receipt for the current Orbit task turn.
---

# Orbit task receipts

From the task checkout, pass the Conn `runId` of the latest prompt Orbit sent
you to `~/.orbit/orbit-receipt <turn-id>` and send one JSON object on standard
input. Every Orbit prompt (the role prompt, or a later one such as a receipt
reminder) names its Conn thread; read that prompt's `runId` there. Use that
`runId` even when you write the receipt in a later run of the same thread, for
example after a background build or subagent you waited on ends. The helper
resolves the Git directory and writes to `orbit/receipts/<turn-id>.json`
inside it.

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

Orbit asks Conn Server to report when your work is settled: no run active or
queued, no question or approval pending, no subagent still working or owing
its result, and no background command or monitor you wait on still running.
Then it reads the receipt and verifies the commit and checks itself.
