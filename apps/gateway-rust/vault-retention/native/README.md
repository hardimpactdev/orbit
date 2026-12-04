# Native Vault retention proof on Beast 4225

`vault-retention-native` ran through Swamp on the existing `nested-gateway` as `orbit`. Each leg used its own loopback-only network and PID namespaces, Gateway database, authenticated caller, NATS broker and Vaultwarden store. The native workflow verified the staged source and fixture hashes before it sent the ordinary keyed DELETE and replay. [Validated workflow](proof.yaml)

| Leg | Gateway source | Native run |
| --- | --- | --- |
| Stock PHP | `e41b21770bcdcebab1299b8476b61246484a48c5` | [`86e9a089-d914-4a5e-b9d4-6a04480c645f`](evidence/php/native-run.yaml) |
| Rust retention | `af927a7b686d6c4ea130398b3432e08fc1b03589` | [`9fc394ba-1b0a-47f5-a7ce-cb7d35085e54`](evidence/rust/native-run.yaml) |

All jobs and assertions succeeded. Both legs returned a succeeded HTTP 202 and replayed the same Operation ID. The separate read-only Vaultwarden observer saw the same item and revision before and after each leg. Local settings and ledger cleanup, the three redacted notices, and the two successful Activity records matched. Gateway traces recorded zero outbound IP connections, and the broker recorded zero machine orders. Only the Rust leg recorded a private admission. The SHA-256 of its running `/proc/<pid>/exe` matched the pinned executable `163ad51ea898ee042ea87226d06f9c61d1708cb4ada4d3e65e6956ada9c4ca36`. [Native comparison and artifact identities](evidence/comparison.json)

Swamp identifies jobs and steps by name within a run. The exported histories, evaluated workflows and result resources retain the native command model IDs, artifact IDs and versions where Swamp records them. After export, a separate check confirmed both scopes and namespaces were gone, then removed the private proof repository and its staged releases and binaries. [Runner cleanup](evidence/runner-cleanup.txt)

The direct HTTP proof remains at `085b8926425b79d8ce7bea21a7941fa87865b0fb`, evidence blob `55190a97297c48ce4c672fbd96316a745faef010`. [Direct HTTP evidence](../evidence.json)
