# Vault retention on Beast 4225

Parent approval `ef29a3012ea70e875e04401604d8a5a2eab45796` covers explicit `keep_items=true`. [Evidence](evidence.json) pins design commit `35d5f5eb84d7ee7a4dd52020535f64494cf7dbbd`, chart `ea814c588b80f445321cdf1011de9b8e041deb1a`, and brief `671264163d0ccb4c0f6b467dbdff15f9e239047a`.

The public PHP route applies the active-peer and Gateway grant checks, the extension switch, and generic keyed replay. A strict `keep_items` boolean selects the private listener when `ORBIT_RUST_VAULT_SOCKET` is set. PHP validates the stored Vault configuration and hands Rust a digest of its stored value. Rust checks the digest and Gateway identity under SQLite's writer reservation. It records queued and succeeded snapshots, clears the ledger and scoped settings, prunes eligible credential snapshots, and releases `vault:<Gateway ID>` in the same commit. The existing subscriber relays the committed notices. PHP still serves the public Operation reader and unselected Vault requests.

## `retain-published-vault-items`

The ordinary HTTP comparison ran stock `e41b21770bcdcebab1299b8476b61246484a48c5` and candidate `af927a7b686d6c4ea130398b3432e08fc1b03589` in separate loopback-only namespaces on the existing Instance. Each used a fresh Gateway database, an active caller with an explicit Gateway grant, and a fresh Vaultwarden 1.34.3 database with an owned organization, a collection and one published item. The observer read the item's ID, revision and collection directly from Vaultwarden's SQLite store before and after each request pair.

| Observation | Stock PHP | Rust retention |
| --- | --- | --- |
| First response | 202, already `succeeded`, `backend=absent` | 202, already `succeeded`, `backend=absent` |
| HTTP elapsed through terminal response | 203.99 ms | 358.02 ms |
| Exact keyed replay | 202, same Operation ID | 202, same Operation ID through PHP replay |
| Private ingress observed | 0 | 1 |
| Gateway IPv4 or IPv6 connects | 0 | 0 |
| `ORDERS`, `RECEIPTS`, `ENGINE` messages | 0 | 0 |
| Independent item and revision observations | Preserved | Preserved |

The two legs produced the same Operation fields apart from timestamps, the same three redacted notices, and the same two successful request Activity rows per leg. Public status showed absent setup and a zero ledger. Both cleared verification, last sync, last error, and obsolete encrypted snapshots, and preserved the unfinished snapshot and the setting at another scope. The isolated databases and processes were removed. The elapsed values are individual samples from the traced PHP development server.

[run-leg](run-leg) stages the specified Git tree and uses [probe.py](probe.py) to drive the stock public route, inspect both databases, and verify notice delivery through the stock subscriber. It expects `vaultwarden`, `nats-server`, the extracted `strace-package`, and their shared libraries under the supplied scratch directory's `artifact` directory. The proof ran directly over HTTP because the local Swamp binary required an account for repository initialization.
