---
name: writing-documentation
description: Use when writing, updating, or auditing Orbit documentation under docs/.
---

# Writing documentation

Write or audit maintained pages under `docs/` against intended behavior, code, and tests.

## Find and check pages

Check `docs/docs.json` for navigation and `docs/openapi.json` for the HTTP API contract. Check accuracy, missing coverage, terminology, and consistency. During a review, return findings to the author. For requested edits, update the affected pages directly.

- **Verify against code and sibling docs.** Never blindly polish outdated prose. Check every claim, endpoint, field, error code, default, and behavior against the actual Rust code in `crates/` and current sibling pages. When rewriting existing docs, the code is the source of truth for current behavior.
- **Preserve heading anchors.** Before renaming or removing a heading, search `docs/` for `#<anchor>` references so existing links stay valid.

## Write as Orbit's own docs

These pages are Orbit's documentation, and Orbit is the only product they describe. Use the repository root as the working directory for Orbit. Conn docs and Conn diagrams have their own guides under `conn/`.

- Use Orbit terminology for Orbit features. Name Conn when linking to the client or its own documentation. Never mention a rebuild, a port, a migration, slices, move steps, legacy behavior, or an old or new Orbit. Never compare the current behavior with an earlier Orbit in page text.
- Use plain Orbit names: `orbit-agent`, `orbit-gateway`, `orbit.>` subjects, `.orbit` domains, `/opt/orbit-runtime`. Name prefixes that config adds for shared nodes never appear in docs.
- A flow chart copied from an earlier Orbit chart may carry an `<Accordion title="Changes from Orbit">` under it that lists what changed. That note is the only place for such a comparison, and it uses only Orbit names.
- Describe a planned endpoint with `<Note>This endpoint is being built.</Note>`, not by naming the project or plan that builds it.
- Before finishing, this prints nothing (from the repository root): `grep -rniE "legacy|migrat|old orbit|slice|rebuil" docs --include='*.mdx' --include='*.mmd' --include='*.json' --exclude-dir=design | grep -viE "migrations"`.

## Structure pages for the reader

Lead with what the reader wants to do, not how Orbit is built internally.

- Open with a clear, concrete summary of what the feature does and when to use it.
- Show the common path and a working example early, then cover options, configuration, limits, and error cases.
- Explain shared rules once on their owning page and link to them.
- Keep change history in Git and contributor workflow in `AGENTS.orbit.md` or `dev/`.

## Writing style

Write clear, direct, natural prose in the present tense: warm, specific, easy to scan, and free of filler. Every sentence should earn its place, without sounding choppy or telegraphic. Vary sentence length naturally.

- **Use plain language.** Choose everyday words over jargon. Introduce a technical or Orbit-specific term only when accuracy requires it and it helps the reader understand. Use the terms in `docs/concepts.mdx` and explain or link unfamiliar ones on first use.
- **Stay concrete.** Describe what a feature actually does, not what it resembles. Be specific enough that the sentence could not describe any other product. Let real facts speak for themselves.
- **Keep user docs free of internal machinery.** Name Orbit and the Node, not internal structs, NATS internals, or storage mechanics unless the reader must know them to use or debug the feature.
- **Be accurate, never speculative.** Never state behavior nobody has decided. Resolve edge cases first. Verify that every example matches the API or MCP contract. Keep required conditions, defaults, limits, and failure behavior intact; never shorten a sentence if it hides a condition or changes the meaning.
- **Keep docs timeless.** Do not name people or approval dates. Write the decision as a rule and give the reason where it helps.

### Headings

Write headings like email subject lines, not movie trailers. Use sentence case.

- Avoid eyebrow labels above headings.
- Only number sections when order matters.
- Avoid rhythmic or contrasting titles (such as "Hard to describe. Easy to recognize."), metaphorical headings, and vague labels ("A closer look", "Why it matters").
- Do not write a heading that merely restates the list beneath it.

### Unslop and condense pass

Before finishing a draft or rewrite, make a tightening pass to strip AI-sounding patterns and dead weight:

- **Cut slogans, clichés, and puffery:** no marketing copy ("Built for teams that ship", "Unlock your potential"), promotional adjectives ("vibrant", "pivotal", "seamless"), or hollow `-ing` openers ("Leveraging…").
- **Cut AI vocabulary and inflated verbs:** avoid "delve", "landscape", "tapestry", "underscore", "nuanced", "ecosystem" (metaphorical), "substrate", "flywheel", "leverage" (as a verb). Prefer plain verbs ("is" over "serves as", "use" over "utilize", "help" over "facilitate").
- **Cut filler and repetition:** remove "in order to" → "to", "it's worth noting that", "not just X, but Y", forced lists of three, synonym cycling, and sentences that restate the previous sentence or summarize the intro.
- **Keep punctuation and emphasis clean:** use active voice where natural, use bold structurally (such as term definitions) rather than decoratively, never use em dashes, and omit emojis.
- **Omit obvious recovery advice:** skip "fix the problem and try again"; document recovery only when it requires a specific action or has a non-obvious consequence.

## Formatting and links

- Write each Markdown paragraph on one line.
- Use tables for request fields, response fields, and error codes.
- Use root-relative Mintlify links without `.md` or `.mdx` (such as `/concepts`).
- Use GitHub URLs for repository files outside `docs/`.
- Keep `##` sections under 5 unbroken paragraphs (break them up with `###` subheadings, lists, tables, or examples), keep bullet lists to at most 8 consecutive items, and lead non-obvious sections with a short prose sentence before a list, table, or code block.

## Flow charts

Each operation has one Mermaid chart, `docs/flows/<family>/<command>.mmd`. It is the contract its implementation and its Swamp proof follow (`AGENTS.orbit.md`, "Feature workflow"), so it is right before the code is written, and it changes before the code does.

- Place a chart on a page with `<div className="flow-at" data-chart="<family>/<command>"></div>`.
- `docs/flow.js` draws a subset of Mermaid's `sequenceDiagram`: `participant`, `Note over`, `alt`/`else`, `opt`, `loop`, `par`/`and`, `autonumber`, and the arrows `->>`, `-->>`, `-x`, `--x`, `-)` and `--)`. It drops any other line without an error, so the check below is what catches one.
- A `%%>` line explains the step above it. `%% lane <id> icon=… pill=… tone=…` styles a lane. `%% source:`, `%% deviation:` and `%% not built yet:` are review notes and stay out of the published data.
- After editing a chart or a placement, run from the repository root:

```sh
python3 docs/flows/build.py
python3 docs/flows/check.py
```

Commit the `docs/flows-data/<area>.js` scripts that `build.py` generates with the chart changes. `check.py` fails when these scripts are out of date, when a chart has a line the renderer does not draw, or when a proof spec names a chart that does not exist.

## Check

Register each new page in `docs/docs.json`. From `docs/`, run:

```sh
npx mint validate
npx mint broken-links
```

Preview locally with `npx mint dev --port 5203` when needed. Return the changed pages and check results.
