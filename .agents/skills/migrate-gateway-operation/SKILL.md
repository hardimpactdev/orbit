---
name: migrate-gateway-operation
description: Migrates one Gateway operation kind from PHP to the Rust Gateway with an optimized chart and an end-to-end proof. Use when porting an Operation's HTTP and MCP entry, engine and receipts to Rust.
---

# Migrate a Gateway operation

Start from the kind's real chart, its PHP entry and its executor primitive. Critique the common path with [flow-tighten](../flow-tighten/SKILL.md). Count hops, writes, bus messages and round trips; remove or merge only work whose access, durability, idempotency, verification and failure outcomes survive.

Before coding, render the proposed revision of every chart of the kind (`bin/docs-flows`, docs preview) for review; mark what is implemented and what is only proposed; run `bin/check-flows`.

Build:

- One family handler serves every surface and key the kind supports, such as HTTP, MCP and Idempotency-Key; test against values PHP produced.
- Boundary types come from the crate that owns them (`orbit-executor-core` for executor orders); add no DTOs.
- Prove the side effect with the real primitive on a target isolated for it: a retry, a repeat as the kind's contract defines it, rejections, a late receipt and a failure.
- Compare PHP and Rust on like-for-like counts and timings; name what is unmeasured.

Parallel lanes own separate kinds and fixtures. Change a shared contract once, with one owner.

After each migration, keep only proven, reusable lessons and replace stale ones.
