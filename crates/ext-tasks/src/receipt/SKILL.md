---
name: orbit-receipt
description: Leave the delivery or review receipt for the current Orbit task turn.
---

# Orbit task receipts

Every Orbit prompt ends with its receipt handoff ID and the exact command.
Run it from the task checkout, or any `git worktree` of it, with the receipt's
one JSON object in a here-document:

```sh
~/.orbit/orbit-receipt <handoff-id> <<'EOF'
{"check_results": [{"command": "cargo test", "status": "passed"}], "verification_summary": "..."}
EOF
```

Do not write the receipt to a file in the checkout first: the task's check
refuses a checkout with untracked files. Use the handoff ID of the latest Orbit
prompt (the role prompt, or a later one such as a receipt reminder), even when
you write the receipt in a later run of the same thread, for example after a
background build or subagent you waited on ends. You do not need to look up a
Conn run ID.

The helper checks the receipt before it writes anything. It refuses invalid
JSON, unknown or missing fields, blank text, an abbreviated commit SHA, and a
handoff ID that cannot be a file name (empty, or with spaces, `/`, `\`, `..` or
control characters), prints each error and exits non-zero; fix the receipt and
run it again. It does not know which ID your prompt named: Orbit matches the
receipt against the handoff IDs it dispatched, so copy the ID exactly. On
success it prints the path it wrote,
`<git-common-dir>/orbit/receipts/<handoff-id>.json`, and the commit.

Implementers include `check_results` as a list of objects with `command` and
`status` (`passed`, `failed`, or `skipped`), and `verification_summary` with
what they verified. `candidate_commit` is the full commit SHA; leave it out
to use the checkout's `HEAD`.

Reviewers include `verdict` (`approved` or `changes_requested`) and
`blocking_findings`. Give each finding a `category` and a `description` of the
defect and its consequence. Categories are `regression`, `destructive`,
`failure_state`, `race`, `contract`, `validation`, `outcome_missing`, `docs`,
and `other`. An approved receipt has an empty findings list and includes the
pull request `title` and `body`; a `changes_requested` receipt has at least one
finding. `commit` is the full reviewed SHA; leave it out to use the checkout's
`HEAD`, which must then be the commit you were asked to review.

Orbit asks Conn Server to report when your work is settled: no run active or
queued, no question or approval pending, no subagent still working or owing
its result, and no background command or monitor you wait on still running.
Then it reads the receipt and verifies the commit and checks itself. If it
cannot use the receipt, its reminder says why.
