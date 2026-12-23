---
name: orbit-receipt
description: Leave the delivery or review receipt for the current Orbit task turn.
---

# Orbit task receipts

An implementer prompt ends with its receipt handoff ID and the exact command.
Run it from the task checkout, or any `git worktree` of it, with the receipt's
one JSON object in a here-document:

```sh
~/.orbit/orbit-receipt <handoff-id> <<'EOF'
{"check_results": [{"command": "cargo test --lib parser", "status": "passed"}], "verification_summary": "..."}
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

Include `objective_evidence` in the delivery and
in an approved review. The task covers the entire checklist, including repairs.
Give each saved objective ID exactly once, for example
`[{"id":"search","evidence":"The empty query test passed on the candidate."}]`.
Describe the work and evidence for each criterion. Say which commands you did
not run. Orbit runs objective commands on each candidate check. Reviewers assess every
criterion independently on the checked commit. A blocked review or a request
for changes may omit this list or report only the criteria assessed.

Reviewers use `orbit_review_read` with `view` set to `files` or `diff` for
each available scope (`task`, `round` and `repair`). Use `view` set to `file`
with a repository-relative `path` to read a committed file. Pass each
`next_offset` as `offset` until it is null. Inspect the check evidence too.
Submit the verdict through `orbit_review_receipt` with `handoff_id` from the current
prompt, `commit` with the full checked SHA, and the `verdict` fields below.
Conn checks the active handoff and checkout `HEAD` and runs the validator.
Correct any reported field errors and resubmit during this turn.
Reviewers have no shell, write or delegation access.

- `approved`: you verified the commit and it has no blocking defect. Include
  an empty `blocking_findings` list and the pull request `title` and `body`.
- `changes_requested`: the commit has a defect the implementer must fix.
  Include `blocking_findings` with at least one finding. Give each finding a
  `category` and a `description` of the defect and its consequence. Categories
  are `regression`, `destructive`, `failure_state`, `race`, `contract`,
  `validation`, `outcome_missing`, `docs`, and `other`.
- `blocked`: you could not verify the commit because this task instance lacks a
  capability or environment the verification needs, for example the Gateway API,
  a Swamp `proof-verify` run, macOS or another runtime, or network or GitHub
  access. Include
  `capability` (a short name such as `gateway_api`, `swamp_proof_verify`,
  `macos_runtime`, or `network_access`), `reason` (why the commit could not be
  verified), and `required_evidence` (a nonempty list of the checks or evidence
  that would verify it). Leave out `blocking_findings`, `title`, and `body`
  entirely. Orbit keeps the commit as the candidate, counts no review round,
  and pauses the task until an operator resumes the review of the same commit,
  possibly with evidence they verified elsewhere.

```json
{"handoff_id":"<current handoff ID>","commit":"<full reviewed SHA>","verdict":"blocked","capability":"gateway_api","reason":"This task instance has no Gateway token.","required_evidence":["Run the task start proof on a Gateway."]}
```

Only a `blocked` receipt has `capability`, `reason`, or `required_evidence`.

Orbit asks Conn Server to report when your work is settled: no run active or
queued, no question or approval pending, no subagent still working or owing
its result, and no background command or monitor you wait on still running.
Then it reads the receipt and verifies the commit and checks itself. If it
cannot use the receipt, its reminder says why.

Before you write the receipt, end or wait out every background command you
started: wait on it by the exact task ID its start returned, never a guessed
one. Never poll with `pgrep -f` or `pkill -f`: the pattern matches the polling
command itself, so the loop never ends.
