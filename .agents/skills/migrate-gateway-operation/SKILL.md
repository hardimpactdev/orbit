---
name: migrate-gateway-operation
description: Migrates one Gateway operation kind from PHP to the Rust Gateway with an optimized chart and an end-to-end proof. Use when porting an Operation's HTTP and MCP entry, engine and receipts to Rust.
---

# Migrate a Gateway operation

For an implemented family, use [route a Gateway family](../route-gateway-family/SKILL.md) to prove the public address selects Rust. Keep operation parity, family routing and executor primitive evidence distinct.

Start from the kind's real chart, its PHP entry and its executor primitive. Critique the common path with [flow-tighten](../flow-tighten/SKILL.md). Remove or merge only work whose access, durability, idempotency, verification and failure outcomes survive. Before coding, render the proposed chart (`bin/docs-flows`) for review, marking implemented and proposed, and run `bin/check-flows`.

Build:

- One family handler serves every surface and key the kind supports, tested against values PHP produced.
- Use the owning crate's boundary types (`orbit-executor-core` for orders); add no DTOs.
- Compare PHP and Rust on like-for-like counts and timings; name what is unmeasured.

Prove natively in Swamp:

- **One reference case first:** prove a single case end to end as the worked example, in an already provisioned disposable Swamp (such as a nested Gateway), under its own identity and in a separate repository. Never copy a credential.
- **Reach the target natively:** use the existing native models (`@swamp/ssh`, `command/shell`, `@swamp/cfgmgmt`) when the target is reachable. A target in private namespaces needs a small adapter that only enters them and drives fault processes; the firewall.allow spike's is `spikes/laravel-rust-queue/swamp/fixture/fx`. There, requests use `curl --noproxy`, and curl's exit code tells a firewall drop from a missing listener.
- **The steps own the work:** requests, bounded waits, reads and `assert` steps stay in the workflow. Gate the act on its precondition.
- **Clean up whatever happens:** each run gets its own fixture, and a last job tears it down and asserts nothing is left.
- **Port in parallel:** different authors convert distinct existing Bash proof cases at the same time, from the reference example. Each author owns its own workflow and scenario map. Change a shared contract once, with one owner.
- **Evidence:** validate and record each ported case on its own: its scenario id, run id, job, assert step, observed output and expected expression, from native history. Keep failed runs. Record what the original cases check that the port does not.

After each migration, keep only proven lessons and replace stale ones.
