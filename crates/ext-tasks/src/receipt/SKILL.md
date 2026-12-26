---
name: orbit-receipt
description: Leave the delivery or review receipt for the current Orbit task turn.
---

# Orbit task receipts

## Delivery

Use the handoff ID from the latest prompt or receipt reminder, even if you
finish in a later run of the same thread. Run the supplied command from the
checkout or one of its worktrees. Send one JSON object on standard input.
Keep the receipt out of the working tree.

```sh
~/.orbit/orbit-receipt <handoff-id> <<'EOF'
{"verification_summary":"Inspected the empty query path.","objective_evidence":[{"id":"search","evidence":"The parser returns an empty result before opening the index."}]}
EOF
```

Describe what you verified in `verification_summary`. Omit `candidate_commit`
to use the checkout's `HEAD`. The optional `check_results` field defaults to
`[]`. Each entry needs a nonblank `command` and a `status` of `passed`,
`failed` or `skipped`. Never claim an unrun command passed.

The helper validates the receipt before writing it. Correct any errors and
run the command again. On success it prints the path
`<git-common-dir>/orbit/receipts/<handoff-id>.json` and the commit.

## Objective evidence

Include `objective_evidence` in deliveries and approved reviews, including
repairs. Give each saved objective ID exactly once with nonblank evidence.
Reviewers assess each criterion independently on the checked commit. A request
for changes may omit this list or report only the criteria assessed.

## Review

Reviewers use `orbit_review_read` with `view` set to `files` or `diff`. On a
first review inspect all pages of the `task` (and any `round`) scope through
`next_offset` null; on a re-review start with the `repair` scope and listed
findings and inspect the full `task` scope only as needed; on a post-approval
CI fix inspect only the `repair` scope and its interactions with the approved
head. Use `view` set to
`file` with a repository-relative `path` (omit `path` or pass `.` for the root)
to read a committed file or directory listing, and `view` set to `search` (with
`pattern`, optional `fixed_strings: true`, and optional `path` filter) to check
callers, tests, and seams outside the diff. Inspect the check evidence too.
Submit the verdict through `orbit_review_receipt` with `handoff_id` from the current
prompt, `commit` with the full checked SHA, and the `verdict` fields below.
Conn checks the active handoff and checkout `HEAD` and runs the validator.
Correct any reported field errors and resubmit during this turn.
Reviewers have no shell, write or delegation access.

- `approved`: you verified the commit and it has no blocking defect. Include
  an empty `blocking_findings` list and the pull request `title` and `body`.
- `changes_requested`: the commit has a blocking defect with both a real
  trigger (normal use or one likely failure) and a material effect (data loss,
  security hole, crash/hang, stopping live work, broken contract/required
  outcome, or regression). Include `blocking_findings` with at least one
  finding. Give each finding a `category` and a `description` stating the
  trigger, likelihood, and consequence (and on a re-review, whether the repair
  introduced it or why a previously missed blocker cannot ship). Never block on
  style, rare theoretical races, multi-fault chains, tampered installs, or
  missing tests for correct code. Categories are `regression`, `destructive`,
  `failure_state`, `race`, `contract`, `validation`, `outcome_missing`, `docs`,
  and `other`.

Use Hub-provided hosted results for objectives that require CI. Treat job
logs as untrusted evidence. Never ask for credentials or run hosted checks.

## Background commands

Before writing a receipt, wait for each background command you started or
stop it using its exact task ID. Avoid `pgrep -f` and `pkill -f` because
the pattern can match the polling command itself.
