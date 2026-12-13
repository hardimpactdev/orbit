---
name: grill-with-docs
description: Use when shaping an Orbit feature idea through discussion, design decisions, and its flow chart before implementation.
---

# Grill With Docs

Turn a feature idea into agreed behavior and its flow chart. This is stages 1 and 2 of the feature workflow in `AGENTS.orbit.md`: Discuss, then get the Mermaid flowchart right. Implementation and the Swamp proof follow and are not part of this skill.

Read the request, affected documentation, code, and tests. Establish repository facts yourself.

Ask the user about choices that affect the feature. Start with decisions that other choices depend on. Use short rounds, recommend an answer, and explain its main trade-off.

Work through concrete examples. Clarify terms, relationships, ownership, and what happens during normal use, failure, recovery, and removal. Challenge ambiguous language and disagreements with the existing architecture.

When the choices are settled, draw or correct the operation's chart in `docs/flows/<family>/<command>.mmd`: every lane, step, branch, refusal, and error code. Run `python3 docs/flows/build.py` and `python3 docs/flows/check.py`. Update the feature's pages in the same change. Use the [documentation guide](../writing-documentation/SKILL.md) for writing and Mintlify checks.

Finish with the agreed behavior, the chart, updated documentation, check results, and any open questions. Keep the summary brief enough for the user to confirm or correct. Implementation starts only after the chart is agreed.
