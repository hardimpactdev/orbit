---
name: route-gateway-family
description: Switch a complete API family to Rust behind the ordinary PHP Gateway. Use for family selection, public HTTP, MCP and CLI proofs, worker ownership and rollback.
---

# Route one Gateway family

Start with the instance and commit that proved the family handlers. Inventory the named PHP routes, including reads, and record their inputs, MCP tools and Operation polling contract. Read the [family migration guide](../../../docs/contributor-guide.md#port-a-gateway-family-to-rust) for parallel ownership, changes to the PHP reference during the port, and worker handover.

Use the ordinary PHP front controller and its registered middleware. Select all ported routes for a ready family together at the matched API route. The CLI and dashboards already call that address. Both MCP dispatchers reach those routes through the same HTTP kernel. PHP keeps discovery, batch framing, unrelated APIs and Operation polling. Use the existing [firewall setting](../../../docs/reference/gateway-environment.md#firewall-routing-in-the-development-spike) and [native workflow](../../../apps/gateway-rust/swamp/routing) as the worked example. A fixture that injects its own routing middleware only proves that fixture.

- Exercise each public action through HTTP, direct MCP tools, MCP search execution and the existing CLI where supported. Check the real public envelopes and Operation IDs, including poll hints and streamed batch replies.
- Attribute each call to the answering handler. Follow accepted mutations through the public operation read to a terminal state and check the target record. A read must leave the operation count stable. Reuse an idempotency key across clients to verify a single write.
- Check the inputs that PHP actually accepts, including content type and body/query precedence. Firewall forwards Laravel's parsed fields and computes the retry fingerprint from the original public request. A family that accepts files, streaming bodies or exact JSON bytes needs a transport that preserves that contract.
- Send a PHP-owned call through the same address and a mixed MCP batch. Check peer identity, directed access, a single Activity record and a failed write with the Rust backend unavailable. Observe the Operation count. Switch back through the real configuration and reload it. Report exactly which reads, writes and in-flight work crossed that switch.
- For read families, compare list and detail responses against stock PHP on the same fixtures, including redaction, sampling and failed reads. Check which runtime records Activity and whether each read creates an Operation.
- For write families, trace one PHP-owned asynchronous Operation alongside the ported one. Check the owner stored at admission, both authenticated bus deliveries and their target effects. During a worker outage, confirm independent PHP work can settle. After restart or route rollback, check the original Operation ID, receipt and number of effects. Keep the worker available until its last accepted Operation drains. [Firewall worker ownership](../../../docs/reference/gateway-engine.md#firewall-worker-ownership-in-the-development-spike)
- For a family with live notifications, compare stock and candidate through an authorized subscriber, then check the independent poll. [Firewall dashboard cases](../../../apps/gateway-rust/swamp/dashboard-routing/README.md)
- Where target capabilities change the execution path, verify the target's report and the Operation's worker or workflow ID. Trace keyed retries through to the actual host effect. [Firewall on a target without the executor action](../../../apps/gateway-rust/swamp/legacy-routing/README.md)
- Pin the PHP release, Rust binary, native workflow, expectations, observed results and cleanup. Record the actual web worker, socket permissions, database and bus topology. Separate an isolated fixture result from a rehearsal with production-equivalent authentication, process ownership and concurrent PHP work.

Use [operation migration](../migrate-gateway-operation/SKILL.md) when a required handler still needs implementation. Executor primitives act on a single host resource. Family selection and caller admission belong in the Gateway. A receipt from the machine bus proves a different part of the path than a request arriving through the public address.

## Rust builds and disk use

Build the Gateway for routing proofs with `CARGO_BUILD_JOBS=2` and only the features the proof uses. Use `--release` locally only if the proof needs a release binary. Keep one `target/` per checkout or Instance. On Beast, Sabre and Shark, clean the Instance's `target/` when the branch or Instance is finished. Follow the [Cargo ownership check](../../../AGENTS.md#rust-builds-and-disk-use) for teardown and for stale artifacts after `rustup update`. Update this skill with new lessons about proof builds or disk use.
