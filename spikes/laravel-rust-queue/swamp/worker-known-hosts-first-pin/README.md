# Worker known-hosts first-pin comparison

Use the existing authorized private Swamp runner for the single `worker-known-hosts-first-pin-stable-worker` pair from R2. The PHP leg uses stock source `e41b21770bcdcebab1299b8476b61246484a48c5`. The candidate uses the matched PHP source and pinned Rust ELF recorded at handoff. Both legs go through the ordinary PHP Node first-pin endpoint. [Approved chart and brief](../../cluster-tool-node-design/node-worker-known-hosts-r2-review.md)

The owned fixture needs an already-running Linux Node with Swamp and an active app-dev or VPN assignment for the host executor family on the same Node. The already-running workers must use the `orbit` account and see the same existing `/home/orbit/.ssh/known_hosts` and parent as the executor. Capture the effective worker account, passwd and NSS IDs, mount namespace and resolved file identity from both sides. Check the distinct Gateway known-hosts store and the actual executor report and signing-key identity. Use an already-enrolled unpinned test target and an authorized peer that can read the worker's Operations. Confirm the target address and exact Ed25519 public key from the private console before making the request. The runner retains ownership of both fixtures through settlement and cleanup.

The runner's preflight evidence must cover the original Swamp run or authoritative absence for every prior worker publication and Node Add that could still write. Resolve queued starts, unmatched start acknowledgements and apparently terminal Gateway rows with unresolved Swamp state. Check the worker and repository for any other writer, including SSH key learning and cfgmgmt, and keep the worker account and roles fixed. The resulting scope file authorizes one matching first-pin request in that exclusive window. The Gateway additionally verifies the current assignments, bound SQLite store, signer and capability report, and rejects new writer rows past the preflight watermark.

## Runner adapter

For each leg place `fixture.json` in its owner-only evidence directory on the disposable worker and run the probe as the worker's real `orbit` account. The runner supplies its private HTTPS ingress, CA, source address and observed identities. The SQLite path must be the exact leg store, accessible for read-only observation. The identity used for the strict SSH check stays on that worker.

| Fixture field | Runner input |
| --- | --- |
| `case`, `leg` | `worker-known-hosts-first-pin-stable-worker` and `php` or `rust` |
| `fixture_id` | Distinct private runner fixture identity for each leg |
| `database`, `https_ingress`, `ca_file`, `caller_address` | Exact leg store, PHP ingress, its trusted CA and the authorized caller's WireGuard source |
| `worker_id`, `host_role_id`, `pin_node_id`, `caller_node_id` | Actual record IDs for this leg |
| `pin`, `target_user`, `ssh_identity` | Ordinary `{host,type,value}` public pin and the managed SSH user and local fixture identity path |
| `signer_sha256` | SHA-256 of the executor's accepted raw Ed25519 verification key |
| `qualification` | True observations for `native_writers_settled`, `exclusive_worker_and_repo`, `matched_worker_namespaces`, `distinct_gateway_store`, `stable_executor_report` and `target_address_verified`, plus `worker_file_identity` as `[device,inode]` |

1. Run `python3 probe.py prepare <leg-directory>` after obtaining the preflight evidence. The probe checks the file and starting rows and writes the candidate's private `scope.json`. Set `ORBIT_RUST_WORKER_KNOWN_HOSTS_PIN_NODE`, `ORBIT_RUST_WORKER_KNOWN_HOSTS_CALLER_NODE` and `ORBIT_RUST_WORKER_KNOWN_HOSTS_SCOPE_FILE` only in the candidate's isolated PHP process. The scope lasts five minutes. Keep the runner's exclusive window through proof even if the scope has expired. Use the existing private engine socket and matched SQLite and NATS configuration.
2. Start the existing runner's signed-wire and product Swamp observation before `python3 probe.py exercise <leg-directory>`. The probe sends one first pin, discovers the new Operation by its worker and watermark, polls every two seconds, validates the settled result, checks the exact file bytes and stat, and tests a strict connection with host-key updates disabled. It sends an identical replay and verifies the writer watermark and bytes. Use the fixture's independent file and prior public pins for each expected digest.
3. Keep the runner's raw observations and emit `wire.json` alongside each result. Provide `orders` and `receipts` in observation order, with the authenticated `subject`, decoded `body` and common monotonically increasing `observed_seq`. Orders require `signature_verified`. Receipts require the `nonce` from the receipt's NATS message ID. Record the observed product Swamp `starts`, `history_reads` and `cancels` for the one publication, plus the stock `run_id` and `completed_steps`. Count retries separately and retain start, deadline, receipt-forwarding and content-stage observations. The signed-wire format follows the capture used at Schedule proof commit `d1f3b4eb7fe78e0184c1eaf894660fcb8cc5f36a`.
4. Run `python3 probe.py compare <php-directory> <rust-directory>`. A passing pair has matching ordered pin membership and one stock write step. Rust must show the correlated write receipt before the distinct read order, with exactly two signed orders, two receipts and zero product Swamp calls. Capture the existing runner's native verdicts and cleanup. If the bound write remains uncertain, retain its owner and hold with the evidence pending settlement.

## Fixture status

The shared Beast 4225 inventory has Swamp running on `nested-gateway` with `orbit-executor.service` absent. The shared app guests do not run Swamp or the executor. The proven Schedule fixture put Swamp and app-dev on separate Nodes. The existing private runner is reserved for Proof Run, and a disposable co-role worker that passes the checks above has yet to be verified. Native comparison pending.
