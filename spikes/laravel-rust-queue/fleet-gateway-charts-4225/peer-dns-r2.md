# Peer DNS reconciliation R2

## Stock path

The public POST requires an active WireGuard caller with target access. Explicit Gateway artisan maintenance walks Nodes in ID order, compares SHA-256 of JSON [server, peer public key, domains] with the last succeeded intent and skips target-busy errors. Namespace changes schedule no pass. Policy requires active managed Linux, a non-record-only role, WireGuard and pinned SSH identities, and excludes VPN and Gateway roles. The selected server is Node override, then global setting, then VPN Node. It must be usable in the WireGuard subnet. The Gateway canonicalizes and sorts suffixes, removes descendants already covered, and refuses invalid or oversized policy. StartOperation admits target type **peer_dns** with both numeric IDs and pinned SSH intent. The action supplies no explicit lock key. Replay returns the existing Operation.

One stock Swamp run serially edits the managed PostUp, writes the root-owned 0600 marker, changes the live resolver policy on difference and checks both names under a 20 s probe. Successful projection is exactly server and domains. Failed or interrupted projection carries error_code. Writes completed before a later failure can remain. Node removal directly embeds the same workflow under its parent ID with each peer's SSH publication. Node converge has its own network phase and peer child. Neither is an independently admitted fleet.peer_dns Operation. Native doctor/repair uses different lock and rollback semantics.

## Match the merged live-link action

#4430 adds `resolved.link.ensure` to the Gateway signer, the Host action table and the executor dispatcher. It is a fenced Node-target action with an `applied` receipt carrying only the number of settings written. Send exactly `link: orbit`, `servers: [<admitted plain VPN DNS IP>]`, `domains: [<admitted suffixes prefixed with ~, in order>]` and `default_route: false`. The action takes a plain ordered address list of at most eight entries and an ordered route-only domain list of at most 512 entries, without duplicates. These are action limits. The Gateway still renders the narrower Fleet policy and checks the full signed 4 KiB wire size, including the guarded hook order.

Both revisions read DNS, domains and default-route on the named link, including wrapped output, and ignore global and other links. They write each differing setting separately. After a DNS or domain write they reread default-route to account for systemd's automatic change, then reread all three settings as the final check. The initial #4430 parser refuses decorated addresses. #4462 reads a valid extended endpoint and treats a port, TLS name or interface index as drift, even for the intended IP. It replaces the list with the ordered plain addresses. Equivalent spellings of a plain IP still match. A malformed endpoint or unreadable link fails as `resolved.ensure_failed`, a mismatched final policy fails as `resolved.not_converged`, and invalid input fails as `host.input_invalid`. Any failure stops the action at that point. A prior setter can have changed the link before failure.

## Admission, persistent state and independent verification

Select Rust ownership before admission only on an enrolled managed Linux peer with one existing canonical managed hook, a usable independent uplink, a proven peer-writer fence and a compatible resolver. Match Gateway signer/consumer and the running executor to a release manifest whose pinned source includes #4462 and whose exact build digests and advertised action set cover this path. The shared action name and the version label alone cannot distinguish the #4430 behavior. The design checkout holds separate Git objects for the merged revisions. No installed release was qualified in this revision.

The ordinary PHP entry keeps access, exact policy rendering, replay and the stock selection for unmatched or unsupported peers. It binds the admitted Node, peer public key, policy digest, Operation version and owner. Keep the existing peer-configuration writer fence requirement across repair, removal and convergence through terminal settlement. This fence covers the peer resources without acquiring the broad Node hold. Stock-owned Operations, the embedded Swamp child and native doctor/repair keep their original owners. The selected Rust engine worker stays bound on cancel, timeout, redelivery and lost acknowledgement.

| Ordered work | Contract |
| --- | --- |
| Identity and guard | Keep one proposed signed `wireguard.link.read` for the live public key and up state, one signed `file.read` for the hook file digest, and one fixed SSH preflight for canonical hook form, recovery state and independent uplink. Bind SSH to the same admitted Node and captured host keys using strict known-host verification. Emit neither config bytes nor private keys. |
| Persistent hook | Keep the prior guarded `file.line.ensure` design for exactly one existing managed PostUp inside Interface, using a typed literal value-prefix selector and `from_sha256`. At these pins generic first-field matching cannot distinguish unrelated PostUp statements. The selector and cross-path fence remain prerequisites. Preserve other lines, ownership and mode. |
| Persistent marker | Keep `file.ensure` with admitted path, digest-addressed exact bytes, root ownership and 0600 mode. Verify digest and file metadata. |
| Live policy | Send one fenced `resolved.link.ensure` with the exact typed input above after both persistent writes settle. Bind the Node target to the admitted Node ID and the resource to `link` in the input. Require authenticated receipt subject and matching step, action, target and active owner. A successful `applied` result carries 0–3 changes. |
| Resolution | After the live receipt, reuse the stock read-only resolver check via one fixed host-key-pinned SSH invocation on that peer. The two successive `resolvectl query --cache=no` calls share the stock 20 s probe budget. Require `gateway.orbit` through `orbit` and `example.com` outside it. Use the existing SSH transport with bounded timeout and output. Run it even after `applied(0)`. The action's readback certifies settings only. |

Keep a stable `<operation-id>:<step>` for each fenced write and immutable input on a resend with a fresh nonce and expiry. Treat the receipt count as setter evidence, including when a duplicate delivery returns the first receipt. Settle an uncertain write against the matching journal and live evidence under the fence before advancing or issuing fresh work. The chosen owner records bounded step failures in the stock result shape. It leaves already applied effects in place and preserves the exact successful result, `server` and `domains`, only after the independent check. The WireGuard owner still owns persistent config and its fence. The Host executor owns the merged action. The Gateway worker owns selection, the fixed read-only check, sequencing and projection.

## Exact counts

Per peer, one fresh POST admits one root and zero child Operations. The explicit sweep admits one root per selected peer that gets past admission. A same-key replay creates zero new Operations and sends zero orders. The stock root runs one Swamp workflow with four sequential steps. On matching live policy the stock shell checks three settings and runs zero setters. On drift it checks through the first mismatch, then its three setters run in order if each succeeds. The existing final check makes two uncached queries on a passing run.

The R1 and R2 charts each have 12 rendered rows and 11 on the common path with one poll shown. On an uninterrupted R2 pass there are five signed requests, comprising two reads and three fenced write orders, plus two pinned SSH invocations, comprising preflight and verification. The final SSH invocation makes two DNS queries. These seven host dispatches exclude acknowledgement traffic, artifact/content transport, reconciliation retries and public polls. A fresh no-change Operation still issues the same checks and orders.

| Successful live-policy action | Setting reads | Setters and receipt changes | Total resolvectl calls |
| --- | ---: | ---: | ---: |
| All three settings already match | 6 | 0 | 6 |
| Only default-route requires a setter | 6 | 1 | 7 |
| DNS or domains require one setter and the flag holds | 7 | 1 | 8 |
| DNS or domains require one setter and the flag also needs a setter | 7 | 2 | 9 |
| DNS and domains both require setters and the flag holds | 7 | 2 | 9 |
| All three settings require setters | 7 | 3 | 10 |

Each action call has a 10 s bound. An extended endpoint alone costs eight calls and one change when the flag still matches after the DNS setter. The next fresh execution then costs six calls and zero changes. An automatic flag change that leaves the desired flag needs no flag setter and adds nothing to the count. The merged source tests cover decorated endpoint replacement and fresh repeat. They are static references here.

## Phase 1 audit

Reviewed PHP, workflow and executor contracts at `f9f06d2cb1917ed750371897a5805e0af5b797fe`. ADR 0275 assigns signed orders, receipts, nonces and subject builders to `orbit-nats`. Stock PHP retains its wire-compatible engine bus and each selected root retains its bound owner through terminal settlement.

Stock admits no broad Node hold and does not require the hook to exist. Its line step can insert one after `[Interface]`. The signed slice requires exactly one pre-existing canonical hook, an authoritative cross-writer fence, a typed live WireGuard link/public-key read and a section-aware digest-guarded hook replacement. None of those three contracts is established by #4455/#4465. The existing `file.line.ensure` first-field selector cannot distinguish multiple PostUp lines or scope them to Interface. Use a digest-only file read and keep private configuration bytes off the wire. The preflight must bind its hook observation to the digest used by the write.

On timeout or cancellation, stop new dispatch and settle any outstanding write under its bound owner before releasing the fence. Success returns only server/domains; failure and interruption return error_code. The stock resolver shell compares text and runs all three setters after a mismatch. R2's narrower per-setting writes are an intentional implementation difference; independent split-resolution and persistent state must agree.

## Planned comparison · peer-dns-split-policy

Use equivalent disposable private Linux peers with one older canonical hook, an enrolled signed Node, a private gateway.orbit answer and a separate public resolver for example.com. Read the preceding state and submit one fresh-key POST per leg through ordinary PHP. Poll the returned Operation, assert exact server/domains, independent hook and marker bytes and mode, unchanged unrelated hooks and public resolver, and the live policy and uncached answer/link for both names. Candidate evidence adds ordered receipts and durable owner. Replay the same key and verify the same ID without new writes. Always clean up and independently check absence. Fixture and capabilities remain unqualified. Planned and unrun.

## Exact pins

- Worktree base `11e9f2a7d87399c293eb35ae10e142e960d15184`. R1 pair commit `91d9569e81c7857f654c0611612035c7e935fee1`, chart blob `df20cc83396fc4d5be7d337f6525db7efe04f936`, brief blob `88241b7db4438e90f0ff0218f49eb6eaa390da93`. R2 [chart](peer-dns-r2.mmd) blob `ff96790c819ce24f531d7b20d019de44e77a6561`.
- Stock PHP `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. Stock chart `51a90534698649769d78f30138493679f24f3c1e`, workflow `e08c68bc43d3ecc750834759be55075dbaa64f26`, ADR 0226 `a8232455a73e061948dbe96a4a469a07e9095a67` and ADR 0248 `9938e68496474036471f4206b9c73ea1ebf7bde9`. [R1 source index](pins.md)
- #4430 `9aa73a96916cede5a920aea4bbe1661225602755` and #4462 `53d6fd842d2e537f0af76f9f638ec8721aef54dd`.

| Source | #4430 blob | #4462 blob |
| --- | --- | --- |
| `apps/agent/crates/host/src/resolved.rs` | `5d106c59f5cf5d174ba6321acd5c30fc6c180bf5` | `760c12c59e5bcd794636eccc7270d5e6c08a2ac8` |
| `apps/agent/crates/host/src/resolved_tests.rs` | `f8bc001e0b5529832e985603cda7cf93a84a3992` | `492e782a058d42fec33b2615a423f69d1ec54709` |
| `docs/reference/executor.md` | `70d57f0c56fd1307e5fac49f1075435b4dae3534` | `7b8a7b775dfed243c257411b94d83de0c52b59e4` |
| `apps/agent/crates/executor-core/src/action.rs` | `e50959239b2857fcdbfe00d8b7558c4250755c62` | `ab7443f21fb684317694d5ee6a663e2f4f6beaff` |
| `apps/agent/crates/executor/src/lib.rs` | `13dd1e02a6da7ccdddb68355ccc25b7c59d5edf8` | `5787e974e3b8133fa69e1550e126f736f8e2b9e4` |
| `apps/gateway/app/Domain/Executor/ExecutorOrderSigner.php` | `283b77ad924f70788ce23990db6ed05ec25793df` | `a9e6bad6ee693f90b6d12cb7145a0c65ea26ee23` |
