# WebSocket Sync R2 comparison on Beast 4225

`sync-confirm-current` exercises the ordinary Gateway Sync endpoint over an isolated WireGuard link. Each leg starts the pinned Reverb registry runtime and waits for the scheduled PHP closer to complete a job on the fixture's Valkey-backed Operations queue. The probe publishes a signed event before admission and another afterward on the same established TLS WebSocket. The native Swamp assertions also require a correlated report, a succeeded Operation and successful cleanup. [Approved chart](../../websocket-sync-r2/sync.mmd) · [Approved brief](../../websocket-sync-r2/sync-brief.md)

The candidate selects Rust with `ORBIT_RUST_WEBSOCKET_SYNC_SOCKET` in PHP and `SPIKE_WEBSOCKET_SYNC_SOCKET` in the private listener. The PHP engine subscriber uses the existing `ORBIT_RUST_ENGINE_SOCKET` relay configuration. The listener and the Gateway share one SQLite file with the notice table migrated. PHP serves the public envelope and retains runtime reports, settlement, timeout and cancellation.

## Run the case

Build the candidate from its pinned source with a locked Cargo build. Put `CARGO_TARGET_DIR`, `TMPDIR` and `XDG_CACHE_HOME` on disk under `/home/agent` and use one Cargo job. From the Beast worktree, stage the stock source and the candidate executable in the existing nested Gateway. Staging uses the locally installed Reverb source and vendor dependencies at the pinned release.

```bash
spikes/laravel-rust-queue/swamp/websocket-sync-r2/stage stock
spikes/laravel-rust-queue/swamp/websocket-sync-r2/stage rust "$candidate_commit" "$candidate_executable"
```

In `/home/orbit/wsr2/repo` on `nested-gateway`, use the existing Swamp service identity and set `TMPDIR` and the XDG directories under `/home/orbit/wsr2`. Validate the workflow, then use a unique fixture name for each leg.

```bash
swamp workflow validate sync-confirm-current --json
swamp workflow run sync-confirm-current --input owner=stock --input fixture=ws-sync-s1 --timeout 9m --json
swamp workflow run sync-confirm-current --input owner=rust --input fixture=ws-sync-r1 --timeout 9m --json
```

The setup step records the source and artifact hashes. The observation records public round trips, Valkey queue jobs, signed Reverb events, the SQLite notice relay claim and the NATS stream and consumer deltas. Cleanup removes the unattached app, waits for Reverb to report the resulting revision, and removes the private scope and its files. [Native workflow](workflow-sync-confirm-current.yaml)

## Beast result

| Admission owner | Native Swamp run | HTTP 202 to first terminal read | PHP relay claims |
| --- | --- | ---: | ---: |
| Stock PHP | `97aed020-bc7b-4f02-ae96-3698b72c3bb0` | 5.086 s | 0 |
| Candidate Rust | `c7b4bd53-409d-4b55-9b55-08361c0b6486` | 5.111 s | 1 |

Both legs returned a queued Operation at sequence 1 and reached `succeeded` with `result.data.backend=applied`. Each confirmed revision 3 from a fresh report on the established boot. The same app connection received two independently signed events, with one on each side of admission. Each authorized observer received one redacted creation notice and both terminal notices. The NATS deltas showed zero execution deliveries, orders and receipts. Both cleanup assertions passed. [Run and artifact IDs](evidence.json)

The evidence retains two stock attempts that stopped at scheduler setup and one that reached terminal state before the original FPM route count failed. All three passed cleanup. The corrected probe reads original paths from Caddy and verifies the PHP front controller from FPM.
