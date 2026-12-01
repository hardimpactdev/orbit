---
name: migrate-gateway-operation
description: Migrates one Gateway operation kind from PHP to the Rust Gateway with an optimized chart and an end-to-end proof. Use when porting an Operation's HTTP and MCP entry, engine and receipts to Rust.
---

# Migrate a Gateway operation

Start from the kind's real chart, its PHP entry and its executor primitive. Critique the common path with [flow-tighten](../flow-tighten/SKILL.md). Remove or merge only work whose access, durability, idempotency, verification and failure outcomes survive. Before coding, render the proposed chart (`bin/docs-flows`) for review, marking implemented and proposed, and run `bin/check-flows`.

Build:

- One family handler serves every surface and key the kind supports, tested against values PHP produced.
- Use the owning crate's boundary types (`orbit-executor-core` for orders); add no DTOs.
- Compare PHP and Rust on like-for-like counts and timings; name what is unmeasured.

Prove natively in Swamp:

- **Where:** run in an already provisioned disposable Swamp, such as a nested Gateway, under its own identity, in a separate repository. Never copy a credential.
- **Adapter:** a small one only enters isolated namespaces and drives fault processes. Requests (`curl --noproxy`), bounded waits, reads and `assert` steps stay in the workflow.
- **Fixtures:** each run gets its own fixture: namespaces, broker, database and target. A last job tears it down whatever happened and asserts nothing is left. Gate the act on its precondition.
- **Lanes:** one author per workflow and scenario map. The parent owns the fixture, the reference case and the `type: workflow` composition that shows the overlap.
- **Evidence:** a case counts only with its run id, job, assert, observed output and expected expression from native history. Keep failed runs. Record what the original cases file checks and the port does not.

After each migration, keep only proven lessons and replace stale ones.
