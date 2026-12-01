---
name: migrate-gateway-operation
description: Port the behavior of one PHP Gateway Operation to Rust for a family migration. Use for handler, admission, engine and receipt parity against the operation's chart and native cases.
---

# Migrate a Gateway operation

The family stays on PHP while its handlers are ported. Share the handler between caller paths. Keep MCP discovery and tool dispatch at the PHP front door. Include read-only routes in the family inventory even though they have no Operation. Once the whole family is ready, use [route a Gateway family](../route-gateway-family/SKILL.md) to exercise the switch through the public address.

Start from the kind's accepted chart, its PHP entry, its queued work and each supported execution path. Record which Node capabilities and engine settings select a different path. Reuse existing host primitives. For a requested flow change, use [flow-tighten](../flow-tighten/SKILL.md), render the proposed chart with `bin/docs-flows` and run `bin/check-flows`. Preserve the approved chart and expectations during a parity port. Keep a PHP/Rust discrepancy open until a reference run or an explicitly approved expectation resolves it.

Build:

- When the kind has background work, bind its worker owner with the Operation and its steps. Identify which subscriber, reconciler and timeout policy may act on it after the public route switches back.
- Implement the kind’s admission and result once. Test each supported surface and idempotency key against values PHP produced.
- Use the owning crate's boundary types (`orbit-executor-core` for orders); add no DTOs.
- Compare PHP and Rust on like-for-like counts and timings; name what is unmeasured.

Prove natively in Swamp:

- **One reference case first:** prove a single case end to end as the worked example, in an already provisioned disposable Swamp (such as a nested Gateway), under its own identity and in a separate repository. Never copy a credential.
- **Reach the target natively:** use the existing native models (`@swamp/ssh`, `command/shell`, `@swamp/cfgmgmt`) when the target is reachable. A target in private namespaces needs a small adapter that only enters them and drives fault processes; the firewall.allow spike's is `spikes/laravel-rust-queue/swamp/fixture/fx`. There, requests use `curl --noproxy`, and curl's exit code tells a firewall drop from a missing listener.
- **The steps own the work:** requests, bounded waits, reads and `assert` steps stay in the workflow. Gate the act on its precondition.
- **Clean up whatever happens:** each run gets its own fixture, and a last job tears it down and asserts nothing is left.
- **Case ownership.** Preserve the approved case map. When the task assigns multiple authors, give each a distinct workflow and keep one owner for a shared contract.
- **Evidence:** validate and record each ported case on its own: its scenario id, run id, job, assert step, observed output and expected expression, from native history. Keep failed runs. Record what the original cases check that the port does not.

After each migration, keep only proven lessons and replace stale ones.
