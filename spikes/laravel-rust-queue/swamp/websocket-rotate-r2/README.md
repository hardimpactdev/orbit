# WebSocket App Rotate R2 on Beast 4225

`app-rotate-revokes-old-secret` compares ordinary authenticated keyed Rotate through stock PHP and the shared private WebSocket listener. Each run uses disposable WireGuard namespaces, SQLite state, Reverb, a Valkey Operations queue, and the PHP relay. The approved chart and brief remain pinned at `81b0a24ae529eb868bfe6ea2dfcdd1437280b612`.

PHP selects Rotate through `ORBIT_RUST_WEBSOCKET_ROTATE_SOCKET` after public access and keyed replay. A single by-name query samples attachment presence. An attached app uses the stock path. Rust rechecks absence under the SQLite writer. The shared private listener uses `SPIKE_WEBSOCKET_SYNC_SOCKET` and registers Rotate with `SPIKE_WEBSOCKET_ROTATE=1`. Its launcher provides a fixed environment without either Gateway encryption-key variable. PHP prepares the replacement as opaque ciphertext through the stock encrypted model cast.

## Run the case

Build the candidate with the locked manifest, one offline job, incremental builds disabled, and disk-backed Cargo target, scratch and XDG directories. The recorded build reused the warm btrfs release target. Stage the stock source first and use the pinned candidate executable for Rust.

```bash
spikes/laravel-rust-queue/swamp/websocket-rotate-r2/stage stock
spikes/laravel-rust-queue/swamp/websocket-rotate-r2/stage rust "$candidate_commit" "$candidate_executable"
```

Staging uses the existing `orbit` Swamp identity on `nested-gateway` and creates a separate repository in `/home/orbit/wrr2`. From that directory's `repo`, validate and run the native workflow with one unique fixture name per leg.

```bash
swamp workflow validate app-rotate-revokes-old-secret --json
swamp workflow run app-rotate-revokes-old-secret --input root=/home/orbit/wrr2 --input owner=stock --input fixture=ws-rotate-s1 --timeout 9m --json
swamp workflow run app-rotate-revokes-old-secret --input root=/home/orbit/wrr2 --input owner=rust --input fixture=ws-rotate-r1 --timeout 9m --json
```

The probe keeps the original target and control sockets open through admission. It waits for the accepted report and target close, reconnects on the same public key, and sends two event requests that differ only in signature. It observes rejection and a bounded period without delivery before sending the replacement-signed request. The fixture records app and attachment observations and counts the embedded PHP selector `EXISTS` as one SQL statement. It also checks the relay and both successful cleanup steps. [Native workflow](workflow-app-rotate-revokes-old-secret.yaml)

## Beast 4225 result

Stock run `2077cd08-30a5-4862-b354-bb516bb616ba` and Rust run `030c8b05-ea7c-40bd-93b1-1577891c0040` passed the same native case. Both returned public 202 and settled as `succeeded` with `backend=applied` after a fresh report at revision 5 from the established Reverb PID and boot. The target closed with 4201 and reconnected on the same key. The old signature returned HTTP 401 with no event during the one-second observation. The otherwise identical request signed with the replacement returned HTTP 200 and delivered an event. The original control socket received its signed event. Exact replay returned the same receipt without another mutation or notice. [Run and artifact pins](evidence.json)

| Fresh admission or observed traffic | Stock PHP | Rust candidate |
| --- | ---: | ---: |
| App observations | 3 | 2 |
| Attachment observations | 3 | 2 |
| App and attachment SELECT statements | 6 | 3 |
| Private admissions | 0 | 1 |
| Private admissions on exact public replay | 0 | 0 |
| Report PUTs in the observed window | 5 | 3 |
| Sequence-1 creation notices delivered | 1 | 1 |
| Terminal fleet and Operation notices delivered | 2 | 2 |
| PHP relay claims | 0 | 1 |
| Engine deliveries, machine orders, machine receipts and runtime Swamp calls | 0 each | 0 each |

Each leg had one accepted report at the new revision before settlement and one app read for notice routing outside admission. Both cleanup assertions passed. The first stock attempt, `edbf0e4a-aded-46de-ae08-9c3aa446cf5f`, passed the wire checks and cleanup but failed the SQL assertion because the initial audit included that notice-routing read. The fixture directory was empty and all three Rotate scopes were inactive after the candidate. [Comparison and partial attempt](evidence.json)

The focused checks and 20 Pest tests passed. `bin/task-check` stopped at CI planning because the CI table has no entry for the `spikes/` source root. [Check results](evidence.json)
