---
name: route-gateway-family
description: Serve one implemented Gateway family through Rust at the existing public Gateway address. Use for PHP and Rust coexistence, family selection, MCP/API routing, and rollback proofs.
---

# Route one Gateway family

Start with the instance and commit that proved the family handlers. Record the PHP route names, supported verbs, query options, MCP discovery and execution endpoints, and the operations clients poll. An implementation milestone proves handler behavior. A routing milestone requires requests at the shared public address.

The firewall example uses the PHP Gateway's named API route as the selection point. HTTP and both MCP dispatchers converge there. PHP keeps discovery, batch framing, and unrelated reads. Rust receives the original peer over a private Unix socket, handles the selected request, and uses the existing engine and executor. The fixture and native workflow live under [firewall family routing](../../../spikes/laravel-rust-queue/swamp/routing).

- Exercise each public operation through HTTP, direct MCP tools and search execution when supported. Check the real public envelopes and operation IDs, including poll hints and streamed batch replies. Include existing clients whose compatibility is in scope. Agents can use MCP and dashboards can use HTTP independently of a CLI.
- Attribute each call to the answering handler. Follow accepted mutations through the public operation read to a terminal state and check the target record. A read must leave the operation count stable. Reuse an idempotency key across clients to verify a single write.
- Send one unrelated call through the same address, including a mixed MCP batch when available. Check peer identity, directed access, and failure with the Rust handler unavailable. Test an intentional switch back to PHP separately.
- Pin the source, staged binaries, manifest, native run and cleanup. State which entry point actually served the test and whether the change is active outside the fixture.

Use [operation migration](../migrate-gateway-operation/SKILL.md) when a required handler still needs implementation. Executor primitives act on a single host resource. Family selection and caller admission belong in the Gateway. A receipt from the machine bus proves a different part of the path than a request arriving through the public address.
