# Node agent rekey R1 review

Design only. Rotate the observation agent secret on an active managed Linux Node while keeping the executor's machine-bus identity independent. [Optimized chart](node-agent-rekey.mmd)

## Phase 1 source review

Stock reference is `origin/main` at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The transport contract is ADR 0275 and #4490 at `f9f06d2cb1917ed750371897a5805e0af5b797fe` on the migration base. The earlier pins below identify the historical design and fixture.

The private write and match-only read are separate gaps. file.ensure accepts a public blob or a same-host plain source. Shared sealed-box crypto alone does not provide sealed executor input for file.ensure. Reuse systemd.unit.restart with parity=false and systemd.unit.read. Keep any rekey policy and credential promotion in Gateway.

## Existing and source pins

PHP and docs use source `e41b21770bcdcebab1299b8476b61246484a48c5`. The table records the exact blobs.

| Source | Blob |
| --- | --- |
| [docs/cli/node/agent-rekey.mmd](../../../docs/cli/node/agent-rekey.mmd) | `21028ec6a414609180e03b31ae834a0be9e5d1fc` |
| [docs/reference/node-agent.md](../../../docs/reference/node-agent.md) | `70cc26c679e0ef063e0936535f7cb945b1db02c8` |
| [apps/gateway/app/Console/Commands/RekeyNodeAgentCommand.php](../../../apps/gateway/app/Console/Commands/RekeyNodeAgentCommand.php) | `4e7764171361084e74d19ca86e83cc86c7b46c0b` |
| [apps/gateway/app/Domain/Nodes/ManagedNodeEligibility.php](../../../apps/gateway/app/Domain/Nodes/ManagedNodeEligibility.php) | `309da8ac832dd49ecffbe20a2b0342b8697dda61` |
| [apps/gateway/app/Domain/Nodes/NodeAgentRekeyProjection.php](../../../apps/gateway/app/Domain/Nodes/NodeAgentRekeyProjection.php) | `05769d375bdbcd74ca2408691da626faa918de95` |
| [apps/gateway/app/Domain/Nodes/direct-operations.php](../../../apps/gateway/app/Domain/Nodes/direct-operations.php) | `724200e7c8336012bbe342787c8feac86db33000` |
| [swamp/workflows/workflow-operation-node-agent-rekey.yaml](../../../swamp/workflows/workflow-operation-node-agent-rekey.yaml) | `3b8bf42dd92c892d81ce9688946689098bbf05ae` |
| [apps/agent/crates/host/src/unit_once.rs](../../../apps/agent/crates/host/src/unit_once.rs) | `324a19ef81014e0ea3c9a9865ac18e3691c7763e` |
| [apps/agent/crates/host/src/read.rs](../../../apps/agent/crates/host/src/read.rs) | `cb2e16fb5c9a5c21c2016e97bbdac964cbad16d8` |

## Admission, execution and retirement

The actual caller is orbit:node-agent-rekey in Gateway Artisan. It validates managed Linux eligibility and attempt, establishes kind-specific idempotency, stages exactly one vault copy, then uses node:<id>. A refusal deletes the staged copy. The pinned projection stores the new verifier only on first success and deletes the Swamp copy on terminal status. Existing Node Converge's agent phase and role/enrollment paths retain their own authority and must respect this hold.

Replace the five Swamp steps in order with sealed fixed-file ensure, one landed non-parity systemd.unit.restart, one landed systemd.unit.read, one proposed match-only fixed-file digest read, and a Gateway predicate. Landed systemd contract baseline is 589776b56b5e5853f1667364c08dfb16febde56b. File.read can expose digests or sealed content, so provide a narrowly typed boolean comparison and ephemeral private handoff contract. The Process worker bridge and exact source pin in the worker known-hosts brief apply to owner binding only. The stock workflow performs zero signed executor calls.

Retain the bound worker, Node lock and private transfer through reconciliation of a published step. Before known dispatch of the key step cancellation can retire the transfer. After write, restart failure can leave the host on the new secret and Gateway on the old verifier. Project safe failure, require a deliberate fresh attempt once settled and keep the independent recovery route. Deleting the temporary handle must never erase the Node's installed key.

## Planned comparison

agent-rekey-fresh-attempt. On equivalent already-provisioned disposable managed Linux targets with independent executor signing identity, record supported agent liveness and systemd activity. Invoke Artisan once and replay the same attempt. Assert a single Operation, new live agent invocation, matching file verifier and subsequent observation authenticated by the Gateway, old verifier retired and temporary handle gone. Independently confirm owner/mode and no credential appears in public output or logs. Compare zero signed stock exchanges with the four planned candidate calls. Restore only fixture-owned credential state in cleanup. Native comparison pending.
